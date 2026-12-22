//! Durable checkpoints that follow a forkchoice update, on a thread of their own.
//!
//! EthrexDB keeps recent blocks as in-memory overlays and seals them to disk with a durable
//! checkpoint, which takes as long as its writes and fsyncs do. A forkchoice update only has to
//! record that the canonical chain moved, so it calls [`CheckpointWorker::notify`] and returns.
//!
//! One pass runs at a time, and any number of notifications made meanwhile ask for a single
//! further pass. A notification names no block: each pass picks its target from the canonical
//! chain as it is when the target is reserved, so a reorg that lowered the head in between is
//! taken into account.
//!
//! An attached archive commits the blocks of every checkpoint before it is sealed (see
//! [`crate::api::CheckpointArchiveHook`]), on the thread that runs the checkpoint, so it never
//! delays a forkchoice update either.
//!
//! A block that a child is being committed on is held with an [`ExtendedBlockGuard`] meanwhile,
//! and no checkpoint seals past its newest canonical ancestor, so that the child stays
//! committable even if the canonical chain moves away from that block.
//!
//! Anything that replaces or copies the live database, or rewinds it deeply, holds an exclusive
//! [`CheckpointPauseGuard`] so that no checkpoint overlaps it, neither a pass of this thread nor
//! one that relieves capacity for a block being committed. Taking the guard waits for the
//! checkpoints in progress, which themselves may wait for the persist worker and for the
//! EthrexDB branch lock. It must therefore be taken before either, and before any lock the
//! persist worker needs.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use ethrex_common::H256;
use ethrex_common::types::BlockNumber;
use tracing::{debug, error, warn};

use crate::api::{
    CanonicalCheckpointOutcome, CanonicalCheckpointRequest, ExtendedBlocksSource,
    ExtendedBlocksVisitor, StorageBackend,
};
use crate::error::StoreError;

/// Blocks kept unsealed behind the canonical head, and so the depth of historical state that
/// stays readable and of reorgs that need no replay.
const DEFAULT_ETHREXDB_FCU_CHECKPOINT_LAG: u64 = 128;

/// How close to a full rollback window the unsealed depth may get before a checkpoint stops
/// giving way to block execution and may seal blocks it would otherwise retain.
const CAPACITY_PRESSURE_MARGIN: usize = 16;

type Check = Box<dyn Fn() -> Result<(), StoreError> + Send + Sync>;

/// [`DEFAULT_ETHREXDB_FCU_CHECKPOINT_LAG`], kept strictly below the rollback window so that checkpoints
/// always free capacity before execution can use it up.
pub(crate) fn fcu_checkpoint_lag(backend: &dyn StorageBackend) -> u64 {
    let longest = backend.inline_merkle_v2_rollback_window().saturating_sub(1) as u64;
    DEFAULT_ETHREXDB_FCU_CHECKPOINT_LAG.min(longest)
}

/// Whether the overlays above the durable checkpoint are close to their depth or memory limit.
pub(crate) fn under_capacity_pressure(backend: &dyn StorageBackend) -> bool {
    let window = backend.inline_merkle_v2_rollback_window();
    let margin = CAPACITY_PRESSURE_MARGIN.min(window / 8);
    backend.inline_merkle_v2_unsealed_depth() >= window.saturating_sub(margin)
        || backend.inline_merkle_v2_overlay_budget_exhausted()
}

/// Whether the overlays above the durable checkpoint use enough of their memory budget that a
/// checkpoint may not wait for more blocks to seal at once: heavy blocks can spend the budget
/// long before the ring is full.
fn overlay_budget_mostly_used(backend: &dyn StorageBackend) -> bool {
    backend
        .inline_merkle_v2_overlay_pressure()
        .is_some_and(|pressure| {
            pressure.budget_bytes > 0 && pressure.active_bytes >= pressure.budget_bytes / 10 * 7
        })
}

/// A pass about to run.
#[derive(Debug, Clone, Copy)]
struct Pass {
    generation: u64,
    /// See [`CheckpointWorker::notify_once_sealing`].
    min_progress: u64,
}

#[derive(Debug, Default)]
struct WorkerState {
    /// A pass was asked for and has not started.
    pending: bool,
    /// The fewest blocks any of the pending notifications wants sealed.
    min_progress: u64,
    running: bool,
    /// Pauses of either kind: no pass starts while one is held.
    paused_count: usize,
    /// Exclusive pauses: no checkpoint that relieves capacity starts either.
    exclusive_paused_count: usize,
    /// Checkpoints that relieve capacity, running on the threads that asked for them.
    relieving_count: usize,
    shutting_down: bool,
    /// Advanced by every pause, so that a pass that started before one gives up rather than
    /// checkpoint a database that may have been replaced.
    generation: u64,
    last_error: Option<String>,
}

enum PassOutcome {
    Finished,
    /// Paused or shut down before reserving a target.
    Superseded,
}

/// Whether checkpoint passes may start, shared by the checkpoint thread and the pause guards.
///
/// Holds nothing else, and in particular no persist channel sender: a guard that outlives the
/// last [`crate::Store`] handle must not keep the persist worker, which that store's drop joins,
/// waiting for its channel to close.
#[derive(Debug, Default)]
struct PauseControl {
    state: Mutex<WorkerState>,
    changed: Condvar,
}

impl WorkerState {
    fn ask_for_pass(&mut self, min_progress: u64) {
        self.min_progress = if self.pending {
            self.min_progress.min(min_progress)
        } else {
            min_progress
        };
        self.pending = true;
    }
}

impl PauseControl {
    fn lock_state(&self) -> MutexGuard<'_, WorkerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_for_change<'a>(
        &self,
        state: MutexGuard<'a, WorkerState>,
    ) -> MutexGuard<'a, WorkerState> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Blocks that children are being committed on, each listed once per [`ExtendedBlockGuard`].
///
/// Leaf lock: read by checkpoints with the EthrexDB branch lock and the reserved checkpoint
/// target held, so nothing may be locked while holding it.
#[derive(Debug, Default)]
struct ExtendedBlocks(Mutex<Vec<(BlockNumber, H256)>>);

impl ExtendedBlocks {
    fn lock(&self) -> MutexGuard<'_, Vec<(BlockNumber, H256)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps checkpoints from sealing past the newest canonical ancestor of a block until dropped.
/// See [`crate::Store::hold_inline_merkle_v2_parent`].
///
/// Holds only the list of such blocks, so it may outlive every `Store` handle.
#[must_use = "the block is released as soon as the guard drops"]
#[derive(Debug)]
pub struct ExtendedBlockGuard {
    blocks: Arc<ExtendedBlocks>,
    block: (BlockNumber, H256),
}

impl Drop for ExtendedBlockGuard {
    fn drop(&mut self) {
        let mut blocks = self.blocks.lock();
        if let Some(index) = blocks.iter().position(|block| *block == self.block) {
            blocks.swap_remove(index);
        }
    }
}

/// State shared between the checkpoint thread and the [`crate::Store`] handles that drive it.
///
/// Holds no `Store`: the thread keeps this alive, and the store joins the thread when its last
/// handle drops.
pub(crate) struct CheckpointWorker {
    backend: Arc<dyn StorageBackend>,
    /// Waits for queued blocks to be persisted and their data written.
    drain_persist_worker: Check,
    /// Fails when an earlier ambiguous commit left the canonical chain unknown.
    check_canonical_state: Check,
    canonical_head: Box<dyn Fn() -> BlockNumber + Send + Sync>,
    /// The store was opened read-only: it never checkpoints, so no thread is started.
    read_only: bool,
    control: Arc<PauseControl>,
    extended_blocks: Arc<ExtendedBlocks>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for CheckpointWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointWorker")
            .field("state", &self.control.state)
            .finish_non_exhaustive()
    }
}

impl CheckpointWorker {
    pub(crate) fn new(
        backend: Arc<dyn StorageBackend>,
        drain_persist_worker: Check,
        check_canonical_state: Check,
        canonical_head: Box<dyn Fn() -> BlockNumber + Send + Sync>,
        read_only: bool,
    ) -> Self {
        Self {
            backend,
            drain_persist_worker,
            check_canonical_state,
            canonical_head,
            read_only,
            control: Arc::default(),
            extended_blocks: Arc::default(),
            thread: Mutex::default(),
        }
    }

    /// Asks for a checkpoint pass and returns at once. Does nothing on other backends or on a
    /// store opened read-only, which never get a thread: a read-only store refuses every
    /// write, and its shutdown joins no thread.
    pub(crate) fn notify(self: &Arc<Self>) {
        self.notify_once_sealing(1);
    }

    /// [`Self::notify`], but the pass seals nothing until it can seal at least `min_progress`
    /// blocks at once, so that a bulk sync spreads the cost of a checkpoint over them. It does not
    /// wait for that when an earlier pass failed, nor while the overlays are close to a limit.
    pub(crate) fn notify_once_sealing(self: &Arc<Self>, min_progress: u64) {
        if self.read_only || !self.backend.is_inline_merkle_v2() {
            return;
        }
        {
            let mut state = self.control.lock_state();
            // A store that is shutting down takes no further passes.
            if state.shutting_down {
                return;
            }
            let retrying = state.last_error.is_some();
            state.ask_for_pass(if retrying { 1 } else { min_progress.max(1) });
        }
        self.control.changed.notify_all();
        self.ensure_thread();
    }

    /// Keeps every checkpoint that consults this worker from starting until the guard drops,
    /// passes of this thread and checkpoints that relieve capacity alike, after waiting for the
    /// ones in progress.
    ///
    /// Must not be called while holding the EthrexDB branch lock or a lock the persist worker
    /// takes (see the module documentation).
    pub(crate) fn pause_and_quiesce(&self) -> CheckpointPauseGuard {
        let mut state = self.control.lock_state();
        state.paused_count += 1;
        state.exclusive_paused_count += 1;
        state.generation = state.generation.wrapping_add(1);
        while state.running || state.relieving_count > 0 {
            state = self.control.wait_for_change(state);
        }
        drop(state);
        CheckpointPauseGuard {
            control: Arc::clone(&self.control),
            exclusive: true,
        }
    }

    /// Keeps passes of this thread from starting until the guard drops, after waiting for the
    /// one in progress. Checkpoints that relieve capacity still run.
    ///
    /// Must not be called while holding the EthrexDB branch lock or a lock the persist worker
    /// takes (see the module documentation).
    pub(crate) fn pause_thread_and_quiesce(&self) -> CheckpointPauseGuard {
        let mut state = self.control.lock_state();
        state.paused_count += 1;
        state.generation = state.generation.wrapping_add(1);
        while state.running {
            state = self.control.wait_for_change(state);
        }
        drop(state);
        CheckpointPauseGuard {
            control: Arc::clone(&self.control),
            exclusive: false,
        }
    }

    /// Marks a checkpoint that relieves capacity as running until the guard drops, so that
    /// exclusive pauses wait for it. `None` while an exclusive pause is held: no such
    /// checkpoint may start then.
    pub(crate) fn begin_relief(&self) -> Option<ReliefGuard> {
        let mut state = self.control.lock_state();
        if state.exclusive_paused_count > 0 {
            return None;
        }
        state.relieving_count += 1;
        Some(ReliefGuard {
            control: Arc::clone(&self.control),
        })
    }

    /// Whether an exclusive pause is held, which a checkpoint that relieves capacity checks
    /// once more right before it reserves its target.
    pub(crate) fn is_exclusively_paused(&self) -> bool {
        self.control.lock_state().exclusive_paused_count > 0
    }

    /// Keeps every durable checkpoint, this thread's, any other caller's of
    /// [`StorageBackend::checkpoint_inline_merkle_v2_canonical`] that passes
    /// [`Self::with_extended_blocks`], and every other one of a backend given
    /// [`Self::extended_blocks_source`], from sealing past the newest canonical ancestor of
    /// `(number, hash)` until the guard drops. Taken before a child of that block is committed,
    /// so that a reorg meanwhile cannot leave the child's parent state sealed away. A checkpoint
    /// that reserved its target before this returns may still seal past it; the rollback floor
    /// then covers that target already, and the commit of the child refuses to roll back below
    /// it. Never waits.
    pub(crate) fn hold_extended_block(
        &self,
        number: BlockNumber,
        hash: H256,
    ) -> ExtendedBlockGuard {
        self.extended_blocks.lock().push((number, hash));
        ExtendedBlockGuard {
            blocks: Arc::clone(&self.extended_blocks),
            block: (number, hash),
        }
    }

    /// Calls `f` with the blocks held with [`Self::hold_extended_block`], their list locked
    /// meanwhile, for [`CanonicalCheckpointRequest::extended_blocks`].
    pub(crate) fn with_extended_blocks(&self, f: &mut ExtendedBlocksVisitor<'_>) {
        f(&self.extended_blocks.lock());
    }

    /// [`Self::with_extended_blocks`] for [`StorageBackend::set_inline_merkle_v2_extended_blocks`],
    /// holding the list of blocks alone, so the backend holding it holds neither this worker
    /// nor the store.
    pub(crate) fn extended_blocks_source(&self) -> ExtendedBlocksSource {
        let blocks = Arc::clone(&self.extended_blocks);
        Arc::new(move |f: &mut ExtendedBlocksVisitor<'_>| f(&blocks.lock()))
    }

    /// Lets the pass in progress finish, drops any pending one and joins the thread.
    pub(crate) fn shutdown_and_join(&self) {
        {
            let mut state = self.control.lock_state();
            state.shutting_down = true;
            state.pending = false;
        }
        self.control.changed.notify_all();
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }

    fn ensure_thread(self: &Arc<Self>) {
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        // Checked with `thread` held: `shutdown_and_join` sets the flag before taking the
        // handle, so a thread started here is always one it joins.
        if thread.is_some() || self.control.lock_state().shutting_down {
            return;
        }
        let worker = Arc::clone(self);
        match std::thread::Builder::new()
            .name("ethrexdb-checkpoint".to_string())
            .spawn(move || worker.run())
        {
            Ok(handle) => *thread = Some(handle),
            Err(err) => {
                warn!(error = %err, "Failed to start the EthrexDB checkpoint thread; will retry on next FCU");
                // No thread will take the pass, so nothing may wait for it.
                let mut state = self.control.lock_state();
                state.pending = false;
                state.last_error = Some(format!("checkpoint thread failed to start: {err}"));
                drop(state);
                self.control.changed.notify_all();
            }
        }
    }

    fn run(&self) {
        while let Some(pass) = self.next_pass() {
            let outcome = catch_unwind(AssertUnwindSafe(|| self.checkpoint_pass(pass)));
            let mut state = self.control.lock_state();
            state.running = false;
            match outcome {
                Ok(Ok(PassOutcome::Finished)) => state.last_error = None,
                // Run again once the pause ends, unless the store is shutting down.
                Ok(Ok(PassOutcome::Superseded)) => {
                    if !state.shutting_down {
                        state.ask_for_pass(pass.min_progress);
                    }
                }
                Ok(Err(err)) => {
                    warn!(
                        error = %err,
                        "Failed to advance EthrexDB durable checkpoint; will retry on next FCU or flush"
                    );
                    state.last_error = Some(err.to_string());
                }
                Err(_) => {
                    error!("EthrexDB durable checkpoint panicked; will retry on next FCU or flush");
                    state.last_error = Some("checkpoint panicked".to_string());
                }
            }
            drop(state);
            self.control.changed.notify_all();
        }
    }

    /// Waits for a pass to be asked for and marks it running; `None` on shutdown.
    fn next_pass(&self) -> Option<Pass> {
        let mut state = self.control.lock_state();
        loop {
            if state.shutting_down {
                state.pending = false;
                return None;
            }
            if state.pending && state.paused_count == 0 {
                state.pending = false;
                state.running = true;
                return Some(Pass {
                    generation: state.generation,
                    min_progress: state.min_progress,
                });
            }
            state = self.control.wait_for_change(state);
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        let state = self.control.lock_state();
        !state.shutting_down && state.paused_count == 0 && state.generation == generation
    }

    /// Whether the canonical head is far enough above the durable one for a pass to have
    /// `min_progress` blocks to seal. Spares the persist drain on repeated updates of the same
    /// head.
    fn is_due(&self, retain: u64, min_progress: u64) -> bool {
        let durable = self
            .backend
            .inline_merkle_v2_durable_head_block()
            .map_or(0, |(number, _, _)| number);
        (self.canonical_head)().saturating_sub(retain) >= durable.saturating_add(min_progress)
    }

    fn checkpoint_pass(&self, pass: Pass) -> Result<PassOutcome, StoreError> {
        let Pass {
            generation,
            min_progress,
        } = pass;
        let backend = self.backend.as_ref();
        let retain = fcu_checkpoint_lag(backend);
        let due = self.is_due(retain, min_progress)
            || (min_progress > 1 && self.is_due(retain, 1) && overlay_budget_mostly_used(backend));
        if !due && !under_capacity_pressure(backend) {
            return Ok(PassOutcome::Finished);
        }

        // Give way to a payload being executed, for a bounded time and only while capacity
        // allows it.
        let started = Instant::now();
        ethrex_common::utils::new_payload_priority_fence().wait_until_idle_or_cancelled(|| {
            !self.is_current(generation) || under_capacity_pressure(backend)
        });
        let yielded = started.elapsed();
        if !self.is_current(generation) {
            return Ok(PassOutcome::Superseded);
        }

        let started = Instant::now();
        (self.drain_persist_worker)()?;
        let persist_drain = started.elapsed();

        let relieve_capacity = under_capacity_pressure(backend);
        let outcome =
            backend.checkpoint_inline_merkle_v2_canonical(&CanonicalCheckpointRequest {
                retain,
                relieve_capacity,
                extended_blocks: &|f| self.with_extended_blocks(f),
                caller_block: None,
                admit: &|| {
                    (self.check_canonical_state)()?;
                    Ok(self.is_current(generation))
                },
                // Unless capacity runs out, the next forkchoice update runs another pass.
                defer_pivot_recovery: !relieve_capacity,
            })?;
        match outcome {
            CanonicalCheckpointOutcome::Advanced(advance) => {
                debug!(
                    block_number = advance.block_number,
                    block_hash = %advance.block_hash,
                    sealed_blocks = advance.block_number.saturating_sub(advance.previous_durable),
                    target_lag = advance.canonical_head.saturating_sub(advance.block_number),
                    relieve_capacity,
                    yielded_ms = yielded.as_secs_f64() * 1000.0,
                    persist_drain_ms = persist_drain.as_secs_f64() * 1000.0,
                    code_slab_ms = advance.code_slab_flush.as_secs_f64() * 1000.0,
                    wal_sync_ms = advance.wal_sync.as_secs_f64() * 1000.0,
                    checkpoint_through_ms = advance.seal.as_secs_f64() * 1000.0,
                    "Advanced EthrexDB durable checkpoint"
                );
                Ok(PassOutcome::Finished)
            }
            // The next forkchoice update runs another pass, rather than this thread spinning
            // for as long as other callers keep blocks held.
            CanonicalCheckpointOutcome::NothingEligible
            | CanonicalCheckpointOutcome::DeferredByContention => Ok(PassOutcome::Finished),
            CanonicalCheckpointOutcome::NotAdmitted => Ok(PassOutcome::Superseded),
        }
    }

    /// Waits until no pass is running or, short of a shutdown, pending, returning the last
    /// one's error.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn wait_until_idle(&self) -> Option<String> {
        let mut state = self.control.lock_state();
        while state.running || (state.pending && !state.shutting_down) {
            state = self.control.wait_for_change(state);
        }
        state.last_error.clone()
    }

    #[cfg(all(test, feature = "ethrexdb"))]
    pub(crate) fn has_thread(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}

/// Joins the checkpoint thread when the last [`crate::Store`] handle drops.
#[derive(Debug)]
pub(crate) struct CheckpointWorkerOwner(pub(crate) Arc<CheckpointWorker>);

impl Drop for CheckpointWorkerOwner {
    fn drop(&mut self) {
        self.0.shutdown_and_join();
    }
}

/// Keeps EthrexDB durable checkpoints from starting until dropped. See
/// [`crate::Store::pause_inline_merkle_v2_checkpoints`].
///
/// Holds only the pause state, so it may outlive every `Store` handle.
#[must_use = "checkpoints resume as soon as the guard drops"]
#[derive(Debug)]
pub struct CheckpointPauseGuard {
    control: Arc<PauseControl>,
    /// Whether checkpoints that relieve capacity are kept from starting too.
    exclusive: bool,
}

impl Drop for CheckpointPauseGuard {
    fn drop(&mut self) {
        let mut state = self.control.lock_state();
        state.paused_count -= 1;
        if self.exclusive {
            state.exclusive_paused_count -= 1;
        }
        drop(state);
        self.control.changed.notify_all();
    }
}

/// A checkpoint that relieves capacity, running until dropped. See
/// [`CheckpointWorker::begin_relief`].
#[must_use = "exclusive pauses stop waiting for the checkpoint as soon as the guard drops"]
#[derive(Debug)]
pub(crate) struct ReliefGuard {
    control: Arc<PauseControl>,
}

impl Drop for ReliefGuard {
    fn drop(&mut self) {
        self.control.lock_state().relieving_count -= 1;
        self.control.changed.notify_all();
    }
}

#[cfg(all(test, feature = "ethrexdb"))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Condvar;
    use std::time::Duration;

    use ethrex_common::types::{AccountInfo, AccountState, AccountUpdate, BlockHeader, Genesis};
    use ethrex_common::{Address, H256, U256};

    use super::*;
    use crate::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
    use crate::store::write_flushed_upto;
    use crate::{CapacityReliefOutcome, EngineType, Store};

    const WAIT: Duration = Duration::from_secs(30);

    fn finishes_within<T>(thread: &std::thread::JoinHandle<T>, wait: Duration) -> bool {
        let deadline = std::time::Instant::now() + wait;
        while !thread.is_finished() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Holds every checkpoint at the point where its target is reserved until released.
    #[derive(Default)]
    struct Gate {
        state: Mutex<(usize, bool)>,
        changed: Condvar,
    }

    impl Gate {
        fn arrive_and_wait(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.changed.notify_all();
            while !state.1 {
                state = self.changed.wait(state).unwrap();
            }
        }

        fn wait_for_arrivals(&self, count: usize) {
            let state = self.state.lock().unwrap();
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, WAIT, |state| state.0 < count)
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "{} of {count} checkpoints arrived",
                state.0
            );
        }

        fn arrivals(&self) -> usize {
            self.state.lock().unwrap().0
        }

        fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }
    }

    /// A chain of blocks with distinct state roots on an EthrexDB store, built and made
    /// canonical through the same calls block import and forkchoice use.
    struct Chain {
        store: Store,
        backend: Arc<EthrexDbHybridBackend>,
        headers: Vec<BlockHeader>,
        gate: Option<Arc<Gate>>,
        _dir: tempfile::TempDir,
    }

    impl Chain {
        async fn open(limits: Option<(usize, usize)>) -> Self {
            Self::open_with_genesis(limits, Genesis::default()).await
        }

        async fn open_with_genesis(limits: Option<(usize, usize)>, genesis: Genesis) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let backend = Arc::new(match limits {
                Some((ring, budget)) => EthrexDbHybridBackend::open_with_unsealed_limits_for_test(
                    dir.path(),
                    ring,
                    budget,
                )
                .unwrap(),
                None => EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap(),
            });
            let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
            store.add_initial_state(genesis).await.unwrap();
            let genesis = store.get_block_header(0).unwrap().unwrap();
            Self {
                store,
                backend,
                headers: vec![genesis],
                gate: None,
                _dir: dir,
            }
        }

        fn head(&self) -> &BlockHeader {
            self.headers.last().unwrap()
        }

        fn header(&self, number: u64) -> &BlockHeader {
            &self.headers[number as usize]
        }

        /// Executes one block on the head, as block import does, without making it canonical.
        async fn extend(&mut self) -> Result<BlockHeader, StoreError> {
            let balance = U256::from(self.head().number + 1);
            self.extend_with(&[Address::repeat_byte(0x11)], balance)
                .await
        }

        /// [`Self::extend`] with a block that sets each of `accounts` to `balance`.
        async fn extend_with(
            &mut self,
            accounts: &[Address],
            balance: U256,
        ) -> Result<BlockHeader, StoreError> {
            let parent = self.head().clone();
            let header = self.execute_child(&parent, accounts, balance).await?;
            self.headers.push(header.clone());
            Ok(header)
        }

        /// Executes a child of `parent` that sets each of `accounts` to `balance`, as block
        /// import does, without making it canonical.
        async fn execute_child(
            &self,
            parent: &BlockHeader,
            accounts: &[Address],
            balance: U256,
        ) -> Result<BlockHeader, StoreError> {
            let number = parent.number + 1;
            let updates: Vec<AccountUpdate> = accounts
                .iter()
                .map(|address| {
                    let mut update = AccountUpdate::new(*address);
                    update.info = Some(AccountInfo {
                        balance,
                        ..Default::default()
                    });
                    update
                })
                .collect();
            let root = self
                .store
                .preview_flat_v2_state_root(
                    parent.number,
                    parent.hash(),
                    parent.state_root,
                    &updates,
                )?
                .unwrap();
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number,
                state_root: root,
                timestamp: parent.timestamp + 12,
                ..Default::default()
            };
            self.store.add_block_headers(vec![header.clone()]).await?;
            {
                let _v2_guard = self.store.lock_v2_branch_mutation()?;
                self.store.commit_flat_v2_block(
                    parent.number,
                    parent.hash(),
                    parent.state_root,
                    number,
                    header.hash(),
                    None,
                    &updates,
                )?;
            }
            // What the persist worker records once the block's data is written.
            let mut tx = self.backend.begin_write()?;
            write_flushed_upto(tx.as_mut(), number)?;
            tx.commit()?;
            Ok(header)
        }

        async fn fcu(&self, number: u64) -> Result<(), StoreError> {
            let header = self.header(number);
            self.store
                .forkchoice_update(
                    vec![(number, header.hash())],
                    number,
                    header.hash(),
                    None,
                    None,
                )
                .await
        }

        /// Executes `count` blocks, each made canonical as it is added.
        async fn extend_canonical(&mut self, count: u64) {
            for _ in 0..count {
                let header = self.extend().await.unwrap();
                self.fcu(header.number).await.unwrap();
            }
        }

        fn durable(&self) -> u64 {
            self.store.inline_merkle_v2_durable_head_block().unwrap().0
        }

        async fn wait_idle(&self) {
            let error = tokio::time::timeout(
                WAIT,
                self.store.wait_for_inline_merkle_v2_checkpoints_for_test(),
            )
            .await
            .expect("checkpoints settle");
            assert_eq!(error, None);
        }

        fn gate_checkpoints(&mut self) -> Arc<Gate> {
            let gate = Arc::new(Gate::default());
            let hooked = gate.clone();
            self.backend
                .set_checkpoint_reserved_hook(Some(Arc::new(move || hooked.arrive_and_wait())));
            self.gate = Some(gate.clone());
            gate
        }

        fn worker(&self) -> &Arc<CheckpointWorker> {
            self.store.checkpoint_worker()
        }
    }

    /// A worker of its own on the database of `chain`, for a canonical head at its last block.
    /// The forkchoice updates that built `chain` ask the store's worker for a pass that seals
    /// any progress; keep that one paused, so that only the returned worker checkpoints.
    fn worker_beside_the_stores(chain: &Chain) -> Arc<CheckpointWorker> {
        let head = chain.head().number;
        Arc::new(CheckpointWorker::new(
            chain.backend.clone(),
            Box::new(|| Ok(())),
            Box::new(|| Ok(())),
            Box::new(move || head),
            false,
        ))
    }

    impl Drop for Chain {
        fn drop(&mut self) {
            // A failed assertion must not leave a checkpoint held: dropping the store joins it.
            if let Some(gate) = &self.gate {
                gate.release();
            }
            self.backend.set_checkpoint_reserved_hook(None);
        }
    }

    /// Durable checkpoints SHALL leave 128 canonical blocks unsealed by default, every one of
    /// whose state stays readable, and SHALL report that as the retention.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn checkpoints_keep_the_last_128_blocks_readable() {
        let mut chain = Chain::open(None).await;
        assert_eq!(chain.store.inline_merkle_v2_fcu_checkpoint_lag(), 128);
        assert_eq!(chain.store.reorg_retention().unwrap(), 128);

        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 0, "128 blocks fit in the retained window");

        chain.extend_canonical(12).await;
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 12);
        for number in 0..=140 {
            let readable = chain.store.has_block_state(chain.header(number)).unwrap();
            assert_eq!(readable, number >= 12, "block {number}");
            // Genesis has the empty state, which every store can read.
            if number > 0 {
                let view = chain
                    .store
                    .state_view(chain.header(number).state_root)
                    .unwrap();
                assert_eq!(view.is_some(), number >= 12, "state view of block {number}");
            }
        }
    }

    /// A forkchoice update SHALL return while a durable checkpoint it triggered is still
    /// running, and the updates made meanwhile SHALL be served by one more checkpoint.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forkchoice_updates_do_not_wait_for_checkpoints_and_coalesce() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        let gate = chain.gate_checkpoints();

        // Block 129 makes block 1 eligible; its checkpoint stops at the gate.
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);
        assert_eq!(
            chain.backend.inline_merkle_v2_in_flight_checkpoint_target(),
            Some((1, chain.header(1).hash()))
        );

        // Ten more updates complete with that checkpoint held.
        tokio::time::timeout(WAIT, chain.extend_canonical(10))
            .await
            .expect("forkchoice updates return while a checkpoint is in flight");
        assert_eq!(gate.arrivals(), 1);
        assert_eq!(chain.durable(), 0);

        gate.release();
        chain.wait_idle().await;
        assert_eq!(
            gate.arrivals(),
            2,
            "the queued updates share one checkpoint"
        );
        assert_eq!(chain.durable(), 139 - 128);
    }

    /// A reorg that lowers the head while a checkpoint is queued SHALL move the checkpoint's
    /// target down with it: the target comes from the canonical chain when it is reserved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_queued_checkpoint_targets_the_head_after_a_rewind() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        let gate = chain.gate_checkpoints();
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);
        chain.extend_canonical(11).await;

        // The consensus client rewinds the head from 140 to 135.
        let rewound = chain.header(135).hash();
        chain
            .store
            .forkchoice_update(vec![], 135, rewound, None, None)
            .await
            .unwrap();

        gate.release();
        chain.wait_idle().await;
        assert_eq!(
            chain.durable(),
            135 - 128,
            "never past the rewound head's window"
        );
        assert!(
            chain.store.has_block_state(chain.header(140)).unwrap(),
            "the rewound blocks stay unsealed"
        );
    }

    /// While a checkpoint has reserved its target, a forkchoice update or rollback below it
    /// SHALL be refused, and one above it SHALL go through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn moves_below_the_reserved_checkpoint_target_are_refused() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(129).await;
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 1);
        let gate = chain.gate_checkpoints();
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);
        assert_eq!(
            chain.backend.inline_merkle_v2_in_flight_checkpoint_target(),
            Some((2, chain.header(2).hash()))
        );

        let below = chain.header(1).clone();
        let err = chain.fcu(1).await.unwrap_err();
        assert!(err.to_string().contains("in-flight"), "{err}");
        {
            let _v2_guard = chain.store.lock_v2_branch_mutation().unwrap();
            let err = chain
                .store
                .rollback_inline_merkle_v2_to_block(below.number, below.hash(), below.state_root)
                .unwrap_err();
            assert!(err.to_string().contains("in-flight"), "{err}");
        }
        chain.fcu(100).await.unwrap();

        gate.release();
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 2);
        assert!(chain.store.has_block_state(chain.header(100)).unwrap());
    }

    /// Shutting the store down while a checkpoint is in flight SHALL wait for it, then seal up
    /// to the canonical tip.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_waits_for_the_checkpoint_in_flight_and_seals_the_tip() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        let gate = chain.gate_checkpoints();
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);

        let store = chain.store.clone();
        let shutdown = tokio::spawn(async move { store.shutdown().await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!shutdown.is_finished(), "shutdown waits for the checkpoint");
        gate.release();
        tokio::time::timeout(WAIT, shutdown)
            .await
            .expect("shutdown finishes")
            .unwrap()
            .unwrap();
        assert_eq!(chain.durable(), 129);
        assert!(!chain.worker().has_thread());
    }

    /// A pause SHALL wait for the checkpoint in flight, keep queued ones from starting until it
    /// ends, and leave them to run once it does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pause_waits_for_the_checkpoint_in_flight_and_defers_queued_ones() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        let gate = chain.gate_checkpoints();
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);

        let store = chain.store.clone();
        let pause = tokio::spawn(async move { store.pause_inline_merkle_v2_checkpoints().await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !pause.is_finished(),
            "the pause waits for the checkpoint in flight"
        );
        gate.release();
        let guard = tokio::time::timeout(WAIT, pause)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(chain.durable(), 1);

        chain.extend_canonical(5).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(chain.durable(), 1, "no checkpoint starts while paused");

        drop(guard);
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 134 - 128);
    }

    /// Activating a snap-sync pivot SHALL wait for the checkpoint in flight before replacing
    /// the live database.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pivot_activation_waits_for_the_checkpoint_in_flight() {
        struct NoSlots;
        impl crate::api::FlatStateSlotOpener for NoSlots {
            fn open_slots<'a>(
                &'a self,
                _account_hash: H256,
            ) -> Result<crate::api::BulkSlotIter<'a>, StoreError> {
                Ok(Box::new(std::iter::empty()))
            }
        }

        let mut chain = Chain::open(None).await;
        chain.extend_canonical(128).await;
        chain.wait_idle().await;
        let staged = chain
            .store
            .stage_inline_merkle_v2_pivot(
                300,
                H256::repeat_byte(0x0b),
                None,
                true,
                Box::new(std::iter::once(Ok((
                    H256::repeat_byte(0x22),
                    AccountState {
                        nonce: 1,
                        ..Default::default()
                    },
                )))),
                &NoSlots,
            )
            .unwrap();
        let gate = chain.gate_checkpoints();
        chain.extend_canonical(1).await;
        gate.wait_for_arrivals(1);

        let store = chain.store.clone();
        let activation =
            std::thread::spawn(move || store.activate_staged_inline_merkle_v2_pivot(staged));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !activation.is_finished(),
            "activation waits for the checkpoint"
        );
        gate.release();
        activation.join().unwrap().unwrap();
        assert_eq!(chain.store.inline_merkle_v2_head_block().unwrap().0, 300);
    }

    /// A block that does not fit in a full rollback window SHALL be refused with a typed error,
    /// and sealing the older half of the canonical blocks SHALL make room for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relieving_a_full_window_seals_half_the_canonical_blocks() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        assert_eq!(chain.store.inline_merkle_v2_rollback_window(), 7);
        assert_eq!(chain.store.inline_merkle_v2_fcu_checkpoint_lag(), 6);
        let pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;

        let err = chain.extend().await.unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::RollbackWindowFull {
                    block_number: 8,
                    durable_number: 0,
                    window: 7
                }
            ),
            "{err:?}"
        );
        assert!(err.is_unsealed_capacity_exhausted());

        let store = chain.store.clone();
        let mut relief =
            store.inline_merkle_v2_capacity_relief(chain.head().number, chain.head().hash());
        assert_eq!(relief.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(
            chain.durable(),
            4,
            "half of the 7 unsealed canonical blocks, rounded up"
        );
        chain.extend().await.unwrap();
        drop(relief);
        drop(pause);
    }

    /// While a child of a block is being committed, no checkpoint SHALL seal past that block's
    /// newest canonical ancestor, even after a reorg moves the canonical chain off the block,
    /// and relieving capacity SHALL advance the durable head up to that ancestor and stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn checkpoints_never_seal_past_the_fork_point_of_a_block_being_extended() {
        // A window of 15 unsealed blocks, under pressure from 14 on.
        let mut chain = Chain::open(Some((16, 1024 * 1024 * 1024))).await;
        assert_eq!(chain.store.inline_merkle_v2_fcu_checkpoint_lag(), 14);
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(10).await;
        let parent = chain.header(10).clone();
        let fork_point = chain.header(4).clone();

        // A child of block 10 is about to be committed when a reorg replaces blocks 5 to 10.
        let mut relief = chain
            .store
            .inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        let mut branch = vec![fork_point.clone()];
        for _ in 5..=15 {
            let tip = branch.last().unwrap().clone();
            let balance = U256::from(tip.number + 1);
            let header = chain
                .execute_child(&tip, &[Address::repeat_byte(0x22)], balance)
                .await
                .unwrap();
            branch.push(header);
        }
        let tip = branch.last().unwrap().clone();
        chain
            .store
            .forkchoice_update(
                branch[1..]
                    .iter()
                    .map(|header| (header.number, header.hash()))
                    .collect(),
                tip.number,
                tip.hash(),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(under_capacity_pressure(chain.backend.as_ref()));

        // The queued checkpoint relieves the pressure, but only up to block 4.
        drop(pause);
        chain.wait_idle().await;
        assert_eq!(
            chain.durable(),
            2,
            "half of the 4 blocks below the fork point"
        );

        assert_eq!(relief.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 3);
        assert_eq!(relief.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 4);
        assert_eq!(
            relief.relieve().unwrap(),
            CapacityReliefOutcome::NoSealableBlocks,
            "nothing above the fork point is sealed"
        );
        assert_eq!(chain.durable(), 4);
        assert!(chain.store.inline_merkle_v2_can_extend_block(
            fork_point.number,
            fork_point.hash(),
            fork_point.state_root
        ));
        drop(relief);
    }

    /// While a child of block A is being committed, a checkpoint through a descendant B of A and
    /// a copy of the database SHALL fail as conflicting with A and seal nothing, a checkpoint
    /// through an ancestor of A SHALL seal, and a flush SHALL seal only up to A, so the
    /// rollback floor stays at or below A and a competing child of A stays committable. Once A
    /// is released and B executed again, a checkpoint through B SHALL seal B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn explicit_checkpoints_never_seal_past_a_block_being_extended() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(6).await;
        chain.wait_idle().await;
        assert_eq!(chain.durable(), 0, "the default lag retains every block");
        let a = chain.header(2).clone();
        let b = chain.header(5).clone();
        let floor_at_most_a = |chain: &Chain| {
            assert!(
                chain
                    .store
                    .inline_merkle_v2_rollback_floor()
                    .is_some_and(|floor| floor <= a.number),
                "rollback floor {:?} is above block {}",
                chain.store.inline_merkle_v2_rollback_floor(),
                a.number
            );
        };

        let held = chain.store.hold_inline_merkle_v2_parent(a.number, a.hash());
        let refused = chain.store.checkpoint_inline_merkle_v2_through(b.hash());
        assert!(
            matches!(
                refused,
                Err(StoreError::CheckpointConflictsWithHeldBlock { block_number: 5 })
            ),
            "{refused:?}"
        );
        assert_eq!(chain.durable(), 0);
        floor_at_most_a(&chain);
        let copy = tempfile::tempdir().unwrap();
        let refused = chain.store.create_checkpoint(copy.path().join("copy"));
        assert!(
            matches!(
                refused,
                Err(StoreError::CheckpointConflictsWithHeldBlock { block_number: 6 })
            ),
            "{refused:?}"
        );
        assert_eq!(chain.durable(), 0);
        floor_at_most_a(&chain);
        chain
            .store
            .checkpoint_inline_merkle_v2_through(chain.header(1).hash())
            .unwrap();
        assert_eq!(chain.durable(), 1, "blocks below A may be sealed");
        chain.store.flush_all_cfs().unwrap();
        assert_eq!(chain.durable(), a.number, "the flush seals up to A");
        floor_at_most_a(&chain);

        assert!(
            chain
                .store
                .inline_merkle_v2_can_extend_block(a.number, a.hash(), a.state_root)
        );
        let competing = chain
            .execute_child(&a, &[Address::repeat_byte(0x22)], U256::from(99))
            .await
            .unwrap();
        assert_eq!(competing.number, a.number + 1);
        assert_ne!(competing.hash(), chain.header(3).hash());
        drop(held);

        // Committing the competing child dropped B's state, which executing the canonical
        // blocks again, the same way, brings back.
        for number in a.number + 1..=6 {
            let parent = chain.header(number - 1).clone();
            let header = chain
                .execute_child(&parent, &[Address::repeat_byte(0x11)], U256::from(number))
                .await
                .unwrap();
            assert_eq!(header.hash(), chain.header(number).hash());
        }
        chain
            .store
            .checkpoint_inline_merkle_v2_through(b.hash())
            .unwrap();
        assert_eq!(chain.durable(), b.number);
    }

    /// A block registered as being extended while a copy of the database is taken SHALL never see
    /// the rollback floor move past it afterwards. Registered after the copy read the blocks
    /// being extended and before it reserved the canonical tip, it SHALL have the copy refused
    /// with nothing sealed. Registered once the tip is reserved, it SHALL find the floor at the
    /// tip before anything is sealed, and still there once the tip is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_copy_never_raises_the_rollback_floor_past_a_block_registered_meanwhile() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(6).await;
        chain.wait_idle().await;
        let parent = chain.header(2).clone();
        let can_extend_parent = |chain: &Chain| {
            chain.store.inline_merkle_v2_can_extend_block(
                parent.number,
                parent.hash(),
                parent.state_root,
            )
        };
        let copies = tempfile::tempdir().unwrap();

        // The copy's first look at the blocks being extended finds none; the parent is
        // registered right after it.
        let blocks = chain.worker().extended_blocks_source();
        let held = Arc::new(Mutex::new(None));
        chain.backend.set_inline_merkle_v2_extended_blocks({
            let worker = Arc::downgrade(chain.worker());
            let blocks = Arc::clone(&blocks);
            let held = Arc::clone(&held);
            let (number, hash) = (parent.number, parent.hash());
            Arc::new(move |f: &mut ExtendedBlocksVisitor<'_>| {
                blocks(f);
                let mut held = held.lock().unwrap();
                if held.is_none()
                    && let Some(worker) = worker.upgrade()
                {
                    *held = Some(worker.hold_extended_block(number, hash));
                }
            })
        });
        let refused = chain.store.create_checkpoint(copies.path().join("refused"));
        assert!(
            matches!(
                refused,
                Err(StoreError::CheckpointConflictsWithHeldBlock { block_number: 6 })
            ),
            "{refused:?}"
        );
        assert_eq!(chain.durable(), 0);
        assert_eq!(chain.store.inline_merkle_v2_rollback_floor(), Some(0));
        assert_eq!(
            chain.backend.inline_merkle_v2_in_flight_checkpoint_target(),
            None
        );
        assert!(can_extend_parent(&chain));
        chain.backend.set_inline_merkle_v2_extended_blocks(blocks);
        let registered = held.lock().unwrap().take();
        assert!(registered.is_some(), "the parent was registered");
        drop(registered);

        // A second copy stops with the tip reserved and nothing sealed.
        let gate = chain.gate_checkpoints();
        let copy = tokio::task::spawn_blocking({
            let store = chain.store.clone();
            let path = copies.path().join("copy");
            move || store.create_checkpoint(path)
        });
        gate.wait_for_arrivals(1);
        assert_eq!(chain.durable(), 0);
        let held = chain
            .store
            .hold_inline_merkle_v2_parent(parent.number, parent.hash());
        assert_eq!(
            chain.store.inline_merkle_v2_rollback_floor(),
            Some(6),
            "the parent is registered with the floor at the reserved tip"
        );
        assert!(!can_extend_parent(&chain));
        gate.release();
        copy.await.unwrap().unwrap();
        assert_eq!(chain.durable(), 6);
        assert_eq!(chain.store.inline_merkle_v2_rollback_floor(), Some(6));
        assert_eq!(
            chain.backend.inline_merkle_v2_in_flight_checkpoint_target(),
            None
        );
        drop(held);
    }

    /// When sealing the older half of the unsealed blocks frees too little memory for a block,
    /// relieving capacity again SHALL seal more, until the block fits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relieving_capacity_repeatedly_makes_room_for_a_block_one_relief_cannot() {
        // Every block rewrites the same genesis accounts with balances of one length, so that
        // blocks of one kind hold the same overlay memory.
        let small = [Address::from_low_u64_be(0x0fff)];
        let big: Vec<Address> = (0..64)
            .map(|i| Address::from_low_u64_be(0x1000 + i))
            .collect();
        let base = U256::one() << 64;
        let genesis = Genesis {
            alloc: small
                .iter()
                .chain(&big)
                .map(|address| {
                    let account = ethrex_common::types::GenesisAccount {
                        code: Default::default(),
                        storage: Default::default(),
                        balance: base,
                        nonce: 0,
                    };
                    (*address, account)
                })
                .collect(),
            ..Default::default()
        };
        // A one-byte budget refuses every block, reporting the memory it needs.
        let overlay_bytes = |err: StoreError| match err {
            StoreError::OverlayBudgetExceeded { used, .. } => used,
            other => panic!("expected an overlay budget refusal, got {other:?}"),
        };
        let mut probe = Chain::open_with_genesis(Some((64, 1)), genesis.clone()).await;
        let small_bytes = overlay_bytes(probe.extend_with(&small, base + 1).await.unwrap_err());
        let big_bytes = overlay_bytes(probe.extend_with(&big, base + 1).await.unwrap_err());
        drop(probe);
        assert!(
            big_bytes > 4 * small_bytes,
            "a big block ({big_bytes} bytes) holds more than four small ones ({small_bytes})"
        );

        // Two small blocks, then two big ones, and room for half a big block more.
        let budget = 2 * small_bytes + 2 * big_bytes + big_bytes / 2;
        let mut chain = Chain::open_with_genesis(Some((64, budget)), genesis).await;
        let pause = chain.worker().pause_thread_and_quiesce();
        for (number, accounts) in [
            (1u64, &small[..]),
            (2, &small[..]),
            (3, &big[..]),
            (4, &big[..]),
        ] {
            let header = chain.extend_with(accounts, base + number).await.unwrap();
            chain.fcu(header.number).await.unwrap();
        }

        let head = chain.head().clone();
        let store = chain.store.clone();
        let mut relief = store.inline_merkle_v2_capacity_relief(head.number, head.hash());
        let mut reliefs = 0;
        loop {
            match chain.extend_with(&big, base + 5).await {
                Ok(_) => break,
                Err(err) => {
                    assert!(err.is_unsealed_capacity_exhausted(), "{err:?}");
                    assert_eq!(
                        relief.relieve().unwrap(),
                        CapacityReliefOutcome::Advanced,
                        "relief {} freed nothing",
                        reliefs + 1
                    );
                    reliefs += 1;
                }
            }
        }
        assert_eq!(reliefs, 2, "the small blocks alone free too little");
        assert_eq!(chain.durable(), 3);
        drop(relief);
        drop(pause);
    }

    /// A block registered as being extended while a checkpoint picks its target SHALL bound the
    /// target it reserves as if it had been registered before: a block whose fork point is
    /// unknown SHALL leave nothing to seal, and a canonical one SHALL keep everything above it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_block_registered_while_a_checkpoint_picks_its_target_bounds_it() {
        let mut chain = Chain::open(None).await;
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(10).await;
        let worker = chain.worker().clone();

        // Each request registers `block` right after picking its first target, before it
        // reserves one, as a child of `block` about to be committed would.
        let checkpoint_registering = |block: (u64, H256)| {
            let guards = Mutex::new(Vec::new());
            let outcome = chain
                .backend
                .checkpoint_inline_merkle_v2_canonical(&CanonicalCheckpointRequest {
                    retain: 2,
                    relieve_capacity: false,
                    extended_blocks: &|f| worker.with_extended_blocks(f),
                    caller_block: None,
                    admit: &|| {
                        let mut guards = guards.lock().unwrap();
                        if guards.is_empty() {
                            guards.push(worker.hold_extended_block(block.0, block.1));
                        }
                        Ok(true)
                    },
                    defer_pivot_recovery: false,
                })
                .unwrap();
            assert_eq!(guards.lock().unwrap().len(), 1);
            outcome
        };

        let outcome = checkpoint_registering((7, H256::repeat_byte(0xee)));
        assert_eq!(outcome, CanonicalCheckpointOutcome::NothingEligible);
        assert_eq!(chain.durable(), 0);

        let held = chain.header(5);
        let outcome = checkpoint_registering((held.number, held.hash()));
        assert!(
            matches!(outcome, CanonicalCheckpointOutcome::Advanced(advance) if advance.block_number == 5),
            "{outcome:?}"
        );
        assert_eq!(chain.durable(), 5);
        assert!(chain.store.has_block_state(chain.header(6)).unwrap());
        drop(pause);
    }

    /// While checkpoints are paused exclusively, as for a deep reorg, relieving capacity SHALL
    /// seal nothing and SHALL report the pause as the reason, so that a caller can tell it from
    /// a chain with nothing left to seal; once the pause ends, it SHALL seal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relieving_capacity_seals_nothing_while_checkpoints_are_paused_exclusively() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(7).await;
        assert!(
            chain
                .extend()
                .await
                .unwrap_err()
                .is_unsealed_capacity_exhausted()
        );

        let store = chain.store.clone();
        let mut relief =
            store.inline_merkle_v2_capacity_relief(chain.head().number, chain.head().hash());
        assert_eq!(
            relief.relieve().unwrap(),
            CapacityReliefOutcome::DeferredByPause
        );
        assert_eq!(chain.durable(), 0);

        drop(pause);
        assert_eq!(relief.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 4);
        drop(relief);
    }

    /// An exclusive pause SHALL wait for a checkpoint relieving capacity that has reserved its
    /// target, so that nothing is sealed once the pause is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_exclusive_pause_waits_for_a_relief_in_flight() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;
        let gate = chain.gate_checkpoints();

        let store = chain.store.clone();
        let head = chain.head().clone();
        let relieving = std::thread::spawn(move || {
            let mut relief = store.inline_merkle_v2_capacity_relief(head.number, head.hash());
            relief.relieve()
        });
        gate.wait_for_arrivals(1);

        let store = chain.store.clone();
        let pause = tokio::spawn(async move { store.pause_inline_merkle_v2_checkpoints().await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!pause.is_finished(), "the pause waits for the relief");
        gate.release();
        assert_eq!(
            relieving.join().unwrap().unwrap(),
            CapacityReliefOutcome::Advanced
        );
        let pause = tokio::time::timeout(WAIT, pause)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(chain.durable(), 4);
        drop(pause);
        drop(thread_pause);
    }

    /// Relieving capacity on a condition SHALL ask it with canonical updates locked out, right
    /// before reserving its target, and SHALL seal nothing once it no longer holds, as when a
    /// forkchoice update supersedes the blocks the room was for while the relief waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relieving_capacity_seals_nothing_once_its_condition_no_longer_holds() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;

        let current = Arc::new(AtomicBool::new(true));
        let branch_guard = chain.store.lock_v2_branch_mutation().unwrap();
        let store = chain.store.clone();
        let head = chain.head().clone();
        let condition = current.clone();
        let relieving = std::thread::spawn(move || {
            let mut relief = store.inline_merkle_v2_capacity_relief(head.number, head.hash());
            relief.relieve_while(&|| condition.load(Ordering::SeqCst))
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !relieving.is_finished(),
            "the relief waits for canonical updates to be locked out"
        );
        current.store(false, Ordering::SeqCst);
        drop(branch_guard);
        assert_eq!(
            relieving.join().unwrap().unwrap(),
            CapacityReliefOutcome::Withdrawn
        );
        assert_eq!(chain.durable(), 0);

        let store = chain.store.clone();
        let mut relief =
            store.inline_merkle_v2_capacity_relief(chain.head().number, chain.head().hash());
        assert_eq!(
            relief.relieve_while(&|| true).unwrap(),
            CapacityReliefOutcome::Advanced
        );
        assert_eq!(chain.durable(), 4);
        drop(relief);
        drop(thread_pause);
    }

    /// A relief whose condition no longer holds SHALL report that, rather than that nothing was
    /// left to seal, also when the parent's fork point is the durable head, as a forkchoice
    /// update that supersedes the blocks the room was for may leave it: only a chain with
    /// nothing left to seal ends a sync batch as beyond recovery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_relief_given_up_says_so_with_nothing_left_to_seal() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;

        let durable_block = chain.header(chain.durable()).clone();
        let store = chain.store.clone();
        let mut relief =
            store.inline_merkle_v2_capacity_relief(durable_block.number, durable_block.hash());
        assert_eq!(
            relief.relieve_while(&|| false).unwrap(),
            CapacityReliefOutcome::Withdrawn
        );
        assert_eq!(
            relief.relieve_while(&|| true).unwrap(),
            CapacityReliefOutcome::NoSealableBlocks
        );
        assert_eq!(chain.durable(), 0);
        drop(relief);
        drop(thread_pause);
    }

    /// A relief whose condition no longer holds SHALL report that even when another checkpoint
    /// advanced the durable head to the parent's fork point after the relief was created: the
    /// room that frees is for a block the caller gave up on, so reporting the advance would have
    /// the caller try that block again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_relief_given_up_says_so_after_the_durable_head_advanced_meanwhile() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;

        let parent = chain.header(3).clone();
        let store = chain.store.clone();
        let mut relief = store.inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        assert_eq!(relief.durable_head(), Some(0));

        // A relief seals the older half of the blocks up to the fork point at a time: blocks 1
        // and 2, then block 3, after which nothing is left to seal.
        let mut other = store.inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        assert_eq!(other.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 2);
        assert_eq!(other.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        drop(other);
        assert_eq!(
            chain.durable(),
            parent.number,
            "sealed up to the fork point"
        );

        assert_eq!(
            relief.relieve_while(&|| false).unwrap(),
            CapacityReliefOutcome::Withdrawn
        );
        assert_eq!(chain.durable(), parent.number);
        drop(relief);
        drop(thread_pause);
    }

    /// A relief whose condition no longer holds SHALL report that, rather than the exclusive
    /// pause that kept it from sealing, even when another checkpoint advanced the durable head
    /// after the relief was created, whether the condition failed before the relief started or
    /// while it ran: reporting the advance would have the caller try again the block it gave
    /// up on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_relief_given_up_during_an_exclusive_pause_says_so_after_the_durable_head_advanced() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;

        let parent = chain.header(3).clone();
        let store = chain.store.clone();
        let mut relief = store.inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        let mut superseded_meanwhile =
            store.inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        assert_eq!(relief.durable_head(), Some(0));

        // Another relief seals blocks 1 and 2, then block 3, the parent's fork point.
        let mut other = store.inline_merkle_v2_capacity_relief(parent.number, parent.hash());
        assert_eq!(other.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 2);
        assert_eq!(other.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        drop(other);
        assert_eq!(chain.durable(), parent.number);

        let pause = chain.worker().pause_and_quiesce();
        assert_eq!(
            relief.relieve_while(&|| false).unwrap(),
            CapacityReliefOutcome::Withdrawn
        );
        assert_eq!(relief.durable_head(), Some(parent.number));
        // The advance was already answered as withdrawn, so only the pause is left.
        assert_eq!(
            relief.relieve_while(&|| true).unwrap(),
            CapacityReliefOutcome::DeferredByPause
        );

        // The condition holds when the relief starts and fails by the time it ends.
        let asked = AtomicUsize::new(0);
        assert_eq!(
            superseded_meanwhile
                .relieve_while(&|| asked.fetch_add(1, Ordering::SeqCst) == 0)
                .unwrap(),
            CapacityReliefOutcome::Withdrawn
        );
        drop(superseded_meanwhile);

        drop(pause);
        assert_eq!(
            relief.relieve_while(&|| true).unwrap(),
            CapacityReliefOutcome::NoSealableBlocks
        );
        assert_eq!(chain.durable(), parent.number);
        drop(relief);
        drop(thread_pause);
    }

    /// When a block that another import holds at the durable head is all that leaves nothing to
    /// seal below the parent's fork point, relieving capacity SHALL seal nothing and SHALL report
    /// the contention, so that a caller can tell it from a chain with nothing left to seal; a
    /// parent of its own at the durable head SHALL still leave nothing to seal, and once the
    /// other import lets its block go, relieving SHALL seal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relieving_capacity_reports_blocks_held_by_other_imports() {
        let mut chain = Chain::open(Some((8, 1024 * 1024 * 1024))).await;
        let thread_pause = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(7).await;
        assert!(
            chain
                .extend()
                .await
                .unwrap_err()
                .is_unsealed_capacity_exhausted()
        );

        let durable_block = chain.header(chain.durable()).clone();
        let other_import = chain
            .store
            .hold_inline_merkle_v2_parent(durable_block.number, durable_block.hash());
        let store = chain.store.clone();
        let mut relief =
            store.inline_merkle_v2_capacity_relief(chain.head().number, chain.head().hash());
        assert_eq!(
            relief.relieve().unwrap(),
            CapacityReliefOutcome::DeferredByContention
        );
        assert_eq!(chain.durable(), 0);

        let mut stuck =
            store.inline_merkle_v2_capacity_relief(durable_block.number, durable_block.hash());
        assert_eq!(
            stuck.relieve().unwrap(),
            CapacityReliefOutcome::NoSealableBlocks
        );
        drop(stuck);

        drop(other_import);
        assert_eq!(relief.relieve().unwrap(), CapacityReliefOutcome::Advanced);
        assert_eq!(chain.durable(), 4);
        drop(relief);
        drop(thread_pause);
    }

    /// Committing a block on a parent below the EthrexDB head, which rolls the head back first,
    /// SHALL wait for the branch lock, under which checkpoints reserve their targets. Extending
    /// the head SHALL not need it, as when the block pipeline commits from another thread than
    /// the one holding the lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_commit_that_rolls_back_waits_for_the_branch_lock() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(3).await;
        let head = chain.head().clone();
        let below = chain.header(2).clone();
        let branch_guard = chain.store.lock_v2_branch_mutation().unwrap();

        let backend = chain.backend.clone();
        let extending = std::thread::spawn(move || {
            backend.commit_flat_v2_block(
                head.number,
                head.hash(),
                head.state_root,
                4,
                H256::repeat_byte(0x44),
                None,
                &[],
            )
        });
        assert!(
            finishes_within(&extending, WAIT),
            "extending the head does not wait for the branch lock"
        );
        extending.join().unwrap().unwrap();

        let backend = chain.backend.clone();
        let rolling_back = std::thread::spawn(move || {
            backend.commit_flat_v2_block(
                below.number,
                below.hash(),
                below.state_root,
                3,
                H256::repeat_byte(0x33),
                None,
                &[],
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !rolling_back.is_finished(),
            "a commit that rolls back waits for the branch lock"
        );
        drop(branch_guard);
        rolling_back.join().unwrap().unwrap();
        assert_eq!(
            chain.store.inline_merkle_v2_head_block().unwrap().1,
            H256::repeat_byte(0x33)
        );
    }

    /// A forkchoice update that leaves the canonical chain as it is SHALL advance the epoch only
    /// under the branch lock, as a committing update does, so a checkpoint admitted with
    /// canonical updates locked out never reserves its target on the epoch the update ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unchanged_forkchoice_advances_the_epoch_under_the_branch_lock() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(2).await;
        let head = chain.head().clone();
        let epoch = chain.store.fcu_epoch();
        let branch_guard = chain.store.lock_v2_branch_mutation().unwrap();

        let store = chain.store.clone();
        let reaffirming = tokio::spawn(async move {
            store
                .forkchoice_update(
                    vec![(head.number, head.hash())],
                    head.number,
                    head.hash(),
                    None,
                    None,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !reaffirming.is_finished(),
            "the epoch waits for the branch lock"
        );
        assert_eq!(chain.store.fcu_epoch(), epoch);
        drop(branch_guard);
        reaffirming.await.unwrap().unwrap();
        assert_eq!(chain.store.fcu_epoch(), epoch + 1);
    }

    /// A session that only extends the head SHALL fail at once, without waiting for the branch
    /// lock, when the head moved past its parent, and SHALL leave the head where it is. The block
    /// pipeline begins one on a thread of its own while the thread waiting for it holds the
    /// lock, and a commit extending the head, which takes no lock, may land in between.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_extending_a_head_that_moved_fails_without_waiting_for_the_branch_lock() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(3).await;
        let parent = chain.head().clone();
        let branch_guard = chain.store.lock_v2_branch_mutation().unwrap();
        let moved_head = H256::repeat_byte(0x44);
        chain
            .backend
            .commit_flat_v2_block(
                parent.number,
                parent.hash(),
                parent.state_root,
                4,
                moved_head,
                None,
                &[],
            )
            .unwrap();

        let store = chain.store.clone();
        let session = std::thread::spawn(move || {
            store
                .begin_inline_merkle_v2_session_extending_head(
                    parent.number,
                    parent.hash(),
                    parent.state_root,
                    4,
                    H256::repeat_byte(0x45),
                    None,
                )
                .map(drop)
        });
        assert!(
            finishes_within(&session, WAIT),
            "the session does not wait for the branch lock"
        );
        let err = session.join().unwrap().unwrap_err();
        assert!(err.to_string().contains("head moved to block 4"), "{err}");
        assert_eq!(
            chain.store.inline_merkle_v2_head_block().unwrap().1,
            moved_head,
            "nothing is rolled back"
        );
        drop(branch_guard);
    }

    /// A checkpoint that may wait SHALL give up, without waiting for the branch lock, while a
    /// pivot installation has left its recovery files on disk; one that may not SHALL go on to
    /// reconcile them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn checkpoints_that_may_wait_leave_pivot_recovery_files_alone() {
        let mut chain = Chain::open(None).await;
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(10).await;
        let manifest = chain
            ._dir
            .path()
            .join(crate::ETHREXDB_PIVOT_MANIFEST_FILENAME);
        std::fs::write(&manifest, b"{}").unwrap();
        let checkpoint = |defer_pivot_recovery| {
            let backend = chain.backend.clone();
            std::thread::spawn(move || {
                backend.checkpoint_inline_merkle_v2_canonical(&CanonicalCheckpointRequest {
                    retain: 2,
                    relieve_capacity: false,
                    extended_blocks: &|blocks| blocks(&[]),
                    caller_block: None,
                    admit: &|| Ok(true),
                    defer_pivot_recovery,
                })
            })
        };

        let branch_guard = chain.store.lock_v2_branch_mutation().unwrap();
        let deferring = checkpoint(true);
        assert!(
            finishes_within(&deferring, WAIT),
            "a checkpoint that may wait does not wait for the branch lock"
        );
        assert_eq!(
            deferring.join().unwrap().unwrap(),
            CanonicalCheckpointOutcome::NothingEligible
        );
        drop(branch_guard);

        // The manifest written above does not parse, which only reconciling it finds out.
        let err = checkpoint(false).join().unwrap().unwrap_err();
        assert!(err.to_string().contains("pivot manifest"), "{err}");
        assert_eq!(chain.durable(), 0);
        std::fs::remove_file(&manifest).unwrap();
        drop(pause);
    }

    /// A rollback by a caller that does not hold the branch lock SHALL wait for a checkpoint
    /// that is about to reserve its target, and then be refused for discarding that target.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unlocked_rollback_waits_for_a_checkpoint_reserving_its_target() {
        let mut chain = Chain::open(None).await;
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(10).await;
        let reserved = chain.gate_checkpoints();

        // A checkpoint of block 5 that stops with canonical updates locked out, right before
        // it reserves its target.
        let admitting = Arc::new(Gate::default());
        let checkpoint = {
            let backend = chain.backend.clone();
            let admitting = admitting.clone();
            std::thread::spawn(move || {
                backend.checkpoint_inline_merkle_v2_canonical(&CanonicalCheckpointRequest {
                    retain: 5,
                    relieve_capacity: false,
                    extended_blocks: &|blocks| blocks(&[]),
                    caller_block: None,
                    admit: &|| {
                        admitting.arrive_and_wait();
                        Ok(true)
                    },
                    defer_pivot_recovery: false,
                })
            })
        };
        admitting.wait_for_arrivals(1);

        let below = chain.header(3).clone();
        let store = chain.store.clone();
        let rollback = std::thread::spawn(move || {
            store.rollback_inline_merkle_v2_to_block(below.number, below.hash(), below.state_root)
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !rollback.is_finished(),
            "the rollback waits for the checkpoint to reserve its target"
        );

        admitting.release();
        let err = rollback.join().unwrap().unwrap_err();
        assert!(err.to_string().contains("in-flight"), "{err}");
        reserved.release();
        let outcome = checkpoint.join().unwrap().unwrap();
        assert!(
            matches!(outcome, CanonicalCheckpointOutcome::Advanced(advance) if advance.block_number == 5),
            "{outcome:?}"
        );
        assert!(chain.store.has_block_state(chain.header(10)).unwrap());
        drop(pause);
    }

    /// When the unsealed window is nearly full, a checkpoint SHALL seal past the retained
    /// window instead of waiting for room.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn checkpoints_under_capacity_pressure_seal_past_the_retained_window() {
        let mut chain = Chain::open(Some((64, 1024 * 1024 * 1024))).await;
        assert_eq!(chain.store.inline_merkle_v2_fcu_checkpoint_lag(), 62);
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();
        chain.extend_canonical(60).await;
        assert!(under_capacity_pressure(chain.backend.as_ref()));
        drop(pause);
        chain.worker().notify();
        chain.wait_idle().await;
        assert_eq!(
            chain.durable(),
            30,
            "half of the 60 unsealed canonical blocks"
        );
        assert!(!under_capacity_pressure(chain.backend.as_ref()));
    }

    /// A pass asked to seal at least so many blocks at once SHALL seal nothing while fewer can
    /// be sealed, and a notification that wants fewer SHALL bring the same pass forward.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_paced_checkpoint_waits_for_the_blocks_it_was_asked_to_seal() {
        let mut chain = Chain::open(None).await;
        let _paused = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(128 + 8).await;
        let worker = worker_beside_the_stores(&chain);

        worker.notify_once_sealing(9);
        assert_eq!(worker.wait_until_idle(), None);
        assert_eq!(
            chain.durable(),
            0,
            "8 blocks can be sealed, 9 were asked for"
        );

        worker.notify_once_sealing(8);
        assert_eq!(worker.wait_until_idle(), None);
        assert_eq!(chain.durable(), 8);
        worker.shutdown_and_join();

        let mut state = WorkerState::default();
        state.ask_for_pass(9);
        state.ask_for_pass(3);
        state.ask_for_pass(5);
        assert_eq!(state.min_progress, 3, "the most urgent of the pending ones");
        state.pending = false;
        state.ask_for_pass(5);
        assert_eq!(state.min_progress, 5, "a pass that ran no longer counts");
    }

    /// The first pass after a failed one SHALL seal what it can, however many blocks it was
    /// asked to seal at once: a bulk sync must not run on for hundreds of blocks with a
    /// checkpoint that keeps failing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_checkpoint_is_retried_without_waiting_for_more_blocks() {
        let mut chain = Chain::open(None).await;
        let _paused = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(128 + 8).await;
        let worker = worker_beside_the_stores(&chain);

        chain.backend.fail_next_checkpoint_for_test(false);
        worker.notify_once_sealing(8);
        assert!(worker.wait_until_idle().is_some());
        assert_eq!(chain.durable(), 0);

        worker.notify_once_sealing(1_000);
        assert_eq!(worker.wait_until_idle(), None);
        assert_eq!(chain.durable(), 8);
        worker.shutdown_and_join();
    }

    /// A paced checkpoint SHALL not wait for its blocks once the overlays have used most of
    /// their memory budget, which heavy blocks do long before the unsealed window is full.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_paced_checkpoint_runs_early_when_the_overlay_budget_is_mostly_used() {
        let used_by_the_chain = {
            let mut chain = Chain::open(None).await;
            let _paused = chain.worker().pause_thread_and_quiesce();
            chain.extend_canonical(128 + 8).await;
            assert!(!overlay_budget_mostly_used(chain.backend.as_ref()));
            let pressure = chain.backend.inline_merkle_v2_overlay_pressure().unwrap();
            pressure.active_bytes
        };

        let budget = used_by_the_chain / 5 * 6;
        let mut chain = Chain::open(Some((512, budget))).await;
        let _paused = chain.worker().pause_thread_and_quiesce();
        chain.extend_canonical(128 + 8).await;
        assert!(overlay_budget_mostly_used(chain.backend.as_ref()));
        assert!(!under_capacity_pressure(chain.backend.as_ref()));

        let worker = worker_beside_the_stores(&chain);
        worker.notify_once_sealing(1_000);
        assert_eq!(worker.wait_until_idle(), None);
        assert_eq!(chain.durable(), 8);
        worker.shutdown_and_join();
    }

    /// Dropping the last store handle while a pause guard is still held SHALL complete: the
    /// guard keeps nothing alive that the store's drop waits for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_last_store_while_paused_does_not_wait_for_the_guard() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(3).await;
        chain.wait_idle().await;
        let pause = chain
            .store
            .pause_inline_merkle_v2_checkpoints()
            .await
            .unwrap();

        // On a thread of its own, so that a drop that never returns fails the test instead of
        // hanging it.
        let runtime = tokio::runtime::Handle::current();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _runtime = runtime.enter();
            drop(chain);
            let _ = dropped_tx.send(());
            drop(pause);
        });
        dropped_rx
            .recv_timeout(WAIT)
            .expect("the last store handle drops while a pause guard is held");
    }

    /// Once the store shuts down, a forkchoice update SHALL queue no checkpoint, and waiting
    /// for checkpoints SHALL return.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn notifications_after_shutdown_queue_no_checkpoint() {
        let mut chain = Chain::open(None).await;
        chain.extend_canonical(3).await;
        chain.wait_idle().await;
        chain.worker().shutdown_and_join();

        chain.worker().notify();
        assert!(!chain.worker().has_thread());
        tokio::time::timeout(
            WAIT,
            chain.store.wait_for_inline_merkle_v2_checkpoints_for_test(),
        )
        .await
        .expect("waiting for checkpoints returns after shutdown");
    }

    /// A store on another backend SHALL never start a checkpoint thread.
    #[tokio::test]
    async fn other_backends_start_no_checkpoint_thread() {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        store
            .forkchoice_update(vec![], 0, genesis.hash(), None, None)
            .await
            .unwrap();
        assert!(!store.checkpoint_worker().has_thread());
    }

    /// A store opened read-only SHALL refuse a block commit and a commit session without
    /// starting a checkpoint thread, although its zero rollback window reads as a full one.
    #[tokio::test]
    async fn a_read_only_store_refuses_commits_without_starting_a_checkpoint_thread() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
            store.add_initial_state(Genesis::default()).await.unwrap();
            store.shutdown().await.unwrap();
        }
        let store = Store::open_read_only(dir.path()).unwrap();
        assert!(store.is_inline_merkle_v2());
        assert_eq!(store.inline_merkle_v2_rollback_window(), 0);
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let child = H256::repeat_byte(0x01);

        let committed =
            store.commit_flat_v2_block(0, genesis.hash(), genesis.state_root, 1, child, None, &[]);
        assert!(committed.is_err(), "a read-only store refuses the commit");
        let session = store.begin_inline_merkle_v2_session(
            0,
            genesis.hash(),
            genesis.state_root,
            1,
            child,
            None,
        );
        assert!(session.is_err(), "a read-only store refuses the session");
        assert!(!store.checkpoint_worker().has_thread());
        store.shutdown().await.unwrap();
        assert!(!store.checkpoint_worker().has_thread());
    }
}
