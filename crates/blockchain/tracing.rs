use std::time::Duration;

use ethrex_common::{
    Address, H256,
    tracing::{CallTrace, OpcodeTraceResult, PrestateResult},
    types::{Block, BlockHeader, BlockNumber, GenericTransaction},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use ethrex_vm::tracing::OpcodeTracerConfig;
use ethrex_vm::{Evm, EvmError, VmDatabase};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    Blockchain, BlockchainType,
    error::ChainError,
    new_evm,
    vm::{ReplayedVmDatabase, StateOverride, StoreVmDatabase},
};

/// The blocks a trace has to re-execute to rebuild the state its block runs on: the
/// ancestors whose state is not stored, newest first, down to the newest one whose state
/// is, which `base` is the header of.
pub struct TraceParents {
    base: BlockHeader,
    missing: Vec<Block>,
}

impl TraceParents {
    /// The ancestors to re-execute before the traced block, newest first.
    pub fn blocks_to_replay(&self) -> &[Block] {
        &self.missing
    }
}

/// The state a `debug_traceCall` runs on.
pub enum TraceCallState {
    /// The committed state of the block with this header, which the store holds: the call
    /// runs on top of the block without re-executing anything.
    Stored(BlockHeader),
    /// The state `parents` rebuild, with `block` re-executed over it up to (excluding) its
    /// transaction `tx_index`, or whole with its withdrawals when `tx_index` is `None`.
    Replayed {
        block: Box<Block>,
        tx_index: Option<usize>,
        parents: TraceParents,
    },
}

impl TraceCallState {
    /// The header of the block the call runs against.
    pub fn header(&self) -> &BlockHeader {
        match self {
            TraceCallState::Stored(header) => header,
            TraceCallState::Replayed { block, .. } => &block.header,
        }
    }
}

/// A cancellation check over `cancelled`, in the form the EVM takes.
fn cancel_check(cancelled: &AtomicBool) -> impl Fn() -> bool + Sync + '_ {
    move || cancelled.load(Ordering::Acquire)
}

/// The geth override sets applied to a `debug_traceCall`. `Default` means "no
/// overrides", which is every other tracing entry point.
///
/// The two sets reach the VM by different routes, which is why they travel together:
/// the State Override Set wraps the database, while the Block Override Set is already
/// baked into `effective_header` by the caller.
#[derive(Default, Clone)]
pub struct TraceCallOverrides {
    /// State Override Set, already converted by the RPC layer. Shared rather than owned
    /// so building the overlay does not copy it.
    pub state: Arc<BTreeMap<Address, StateOverride>>,
    /// Header the EVM environment is built from when a Block Override Set was given.
    /// The *database* is always built from the real header, so `state_root` and
    /// block-hash ancestor walks still resolve against actual chain state.
    pub effective_header: Option<BlockHeader>,
}

impl TraceCallOverrides {
    fn has_state(&self) -> bool {
        !self.state.is_empty()
    }

    /// True when the overlay must be installed: there is state to overlay, or the
    /// synthetic block sits above the real one.
    ///
    /// A Block Override Set on its own only needs the overlay for its
    /// `BLOCKHASH`-past-the-base-block clamp, and that clamp cannot fire unless `number`
    /// moved forward: LEVM measures its own 256-block window against the synthetic number
    /// (`opcode_handlers/block.rs`), so with the number unchanged or moved down every
    /// number it can reach is already below the base. Overriding only `time`, `coinbase`
    /// or `difficulty` therefore reaches the environment and the fork, never the database
    /// — and on the re-execution path an overlay would otherwise pull the trace through
    /// `ReplayedVmDatabase`'s reconstructed `storage_root` for nothing, which is the same
    /// thing `build_call_trace_vm` avoids for an override-free trace.
    fn needs_overlay(&self, base_block_number: BlockNumber) -> bool {
        self.has_state()
            || self
                .effective_header
                .as_ref()
                .is_some_and(|header| header.number > base_block_number)
    }
}

impl Blockchain {
    /// Outputs the call trace for the given transaction
    /// May need to re-execute blocks in order to rebuild the transaction's prestate, up to the amount given by `reexec`
    pub async fn trace_transaction_calls(
        &self,
        tx_hash: H256,
        reexec: u32,
        timeout: Duration,
        only_top_call: bool,
        with_log: bool,
    ) -> Result<CallTrace, ChainError> {
        // Fetch the transaction's location and the block it is contained in
        let Some((_, block_hash, tx_index)) =
            self.storage.get_transaction_location(tx_hash).await?
        else {
            return Err(ChainError::Custom("Transaction not Found".to_string()));
        };
        let tx_index = tx_index as usize;
        let Some(block) = self.storage.get_block_by_hash(block_hash).await? else {
            return Err(ChainError::Custom("Block not Found".to_string()));
        };
        // Obtain the block's parent state
        let mut vm = self
            .rebuild_parent_state(block.header.parent_hash, reexec)
            .await?;
        // Run the block until the transaction we want to trace
        vm.rerun_block(&block, Some(tx_index))?;
        // Block-absolute log index base: logs emitted by the preceding txs (geth's `logSize`).
        let log_index_base = self.log_index_base(block_hash, tx_index, with_log).await?;
        // Trace the transaction
        timeout_trace_operation(timeout, move || {
            vm.trace_tx_calls(&block, tx_index, only_top_call, with_log, log_index_base)
        })
        .await
    }

    /// Number of logs emitted by the first `tx_count` txs of `block_hash` — the
    /// block-absolute log index base for tracing the tx at that offset (geth's cumulative
    /// `logSize`). Returns 0 when logs aren't collected or there is no preceding tx, so the
    /// receipt lookup is skipped on the common `withLog: false` path.
    pub async fn log_index_base(
        &self,
        block_hash: H256,
        tx_count: usize,
        with_log: bool,
    ) -> Result<u64, ChainError> {
        if !with_log || tx_count == 0 {
            return Ok(0);
        }
        let receipts = self
            .storage
            .get_receipts_for_block_from_index(&block_hash, 0, Some(tx_count))
            .await?;
        let total = receipts
            .iter()
            .map(|r| u64::try_from(r.logs.len()).unwrap_or(u64::MAX))
            .fold(0u64, u64::saturating_add);
        Ok(total)
    }

    /// Outputs the call trace for each transaction in the block along with the transaction's hash.
    /// The whole block is traced in a single blocking pass (system calls then every tx in order),
    /// so `timeout` bounds the entire block trace rather than each transaction.
    /// May need to re-execute blocks in order to rebuild the block's prestate, up to the amount given by `reexec`.
    /// Returns transaction call traces from oldest to newest.
    pub async fn trace_block_calls(
        &self,
        // We receive the block instead of its hash/number to support multiple potential endpoints
        block: Block,
        reexec: u32,
        timeout: Duration,
        only_top_call: bool,
        with_log: bool,
    ) -> Result<Vec<(H256, CallTrace)>, ChainError> {
        // Obtain the block's parent state
        let mut vm = self
            .rebuild_parent_state(block.header.parent_hash, reexec)
            .await?;
        timeout_trace_operation(timeout, move || {
            vm.trace_block_calls(&block, only_top_call, with_log)
        })
        .await
    }

    /// Outputs the prestate trace for the given transaction.
    /// If `diff_mode` is true, returns both pre and post state; otherwise returns only pre state.
    /// `include_empty` keeps default-state entries in pre (only valid when `diff_mode` is false).
    /// May need to re-execute blocks in order to rebuild the transaction's prestate, up to the amount given by `reexec`.
    pub async fn trace_transaction_prestate(
        &self,
        tx_hash: H256,
        reexec: u32,
        timeout: Duration,
        diff_mode: bool,
        include_empty: bool,
    ) -> Result<PrestateResult, ChainError> {
        let Some((_, block_hash, tx_index)) =
            self.storage.get_transaction_location(tx_hash).await?
        else {
            return Err(ChainError::Custom("Transaction not Found".to_string()));
        };
        let tx_index = tx_index as usize;
        let Some(block) = self.storage.get_block_by_hash(block_hash).await? else {
            return Err(ChainError::Custom("Block not Found".to_string()));
        };
        let (mut replay, base_db) = self
            .rebuild_parent_state_with_db(block.header.parent_hash, reexec)
            .await?;
        // Run the block until the transaction we want to trace, then trace it against a
        // fresh cache over that state, so the accounts the earlier transactions loaded do
        // not show up as accounts this one touched.
        replay.rerun_block(&block, Some(tx_index))?;
        let mut vm = self.new_evm(ReplayedVmDatabase::new(
            base_db,
            replay.get_state_transitions()?,
        ))?;
        drop(replay);
        timeout_trace_operation(timeout, move || {
            vm.trace_tx_prestate(&block, tx_index, diff_mode, include_empty)
        })
        .await
    }

    /// Outputs the prestate trace for each transaction in the block along with the transaction's hash.
    /// If `diff_mode` is true, returns both pre and post state per tx; otherwise returns only pre state.
    /// `include_empty` keeps default-state entries in pre (only valid when `diff_mode` is false).
    /// The whole block is traced in a single blocking pass, so `timeout` bounds the entire trace.
    /// May need to re-execute blocks in order to rebuild the block's prestate, up to the amount given by `reexec`.
    /// Returns prestate traces from oldest to newest transaction.
    pub async fn trace_block_prestate(
        &self,
        block: Block,
        reexec: u32,
        timeout: Duration,
        diff_mode: bool,
        include_empty: bool,
    ) -> Result<Vec<(H256, PrestateResult)>, ChainError> {
        let (replay, base_db) = self
            .rebuild_parent_state_with_db(block.header.parent_hash, reexec)
            .await?;
        let blockchain_type = self.options.r#type.clone();
        timeout_trace_operation(timeout, move || {
            trace_block_prestate_isolated(
                &blockchain_type,
                replay,
                base_db,
                &block,
                diff_mode,
                include_empty,
                None,
            )
            .map(|(traces, _)| traces)
        })
        .await
    }

    /// Outputs the per-opcode (EIP-3155) trace for the given transaction.
    /// May need to re-execute blocks in order to rebuild the transaction's prestate, up to the amount given by `reexec`.
    pub async fn trace_transaction_opcodes(
        &self,
        tx_hash: H256,
        reexec: u32,
        timeout: Duration,
        cfg: OpcodeTracerConfig,
    ) -> Result<OpcodeTraceResult, ChainError> {
        let Some((_, block_hash, tx_index)) =
            self.storage.get_transaction_location(tx_hash).await?
        else {
            return Err(ChainError::Custom("Transaction not Found".to_string()));
        };
        let tx_index = tx_index as usize;
        let Some(block) = self.storage.get_block_by_hash(block_hash).await? else {
            return Err(ChainError::Custom("Block not Found".to_string()));
        };
        let mut vm = self
            .rebuild_parent_state(block.header.parent_hash, reexec)
            .await?;
        vm.rerun_block(&block, Some(tx_index))?;
        timeout_trace_operation(timeout, move || vm.trace_tx_opcodes(&block, tx_index, cfg)).await
    }

    /// Outputs the opcode (EIP-3155) trace for each transaction in the block along with
    /// the transaction's hash.
    /// The whole block is traced in a single blocking pass, so `timeout` bounds the entire trace.
    /// May need to re-execute blocks in order to rebuild the block's prestate, up to the amount
    /// given by `reexec`.
    /// Returns traces from oldest to newest transaction.
    pub async fn trace_block_opcodes(
        &self,
        block: Block,
        reexec: u32,
        timeout: Duration,
        cfg: OpcodeTracerConfig,
    ) -> Result<Vec<(H256, OpcodeTraceResult)>, ChainError> {
        let mut vm = self
            .rebuild_parent_state(block.header.parent_hash, reexec)
            .await?;
        timeout_trace_operation(timeout, move || vm.trace_block_opcodes(&block, cfg)).await
    }

    /// Traces a synthetic `eth_call`-shaped request (`debug_traceCall`) with the callTracer.
    /// The call runs against `block`'s state: `None` uses the block's committed post-state
    /// (geth's "on top of the block" default), while `Some(i)` rebuilds the state up to (but
    /// excluding) the block's transaction `i`. See [`Self::build_call_trace_vm`] for the
    /// state-sourcing and `reexec` details.
    #[allow(clippy::too_many_arguments)]
    pub async fn trace_call_calls(
        &self,
        block: Block,
        tx_index: Option<usize>,
        transaction: GenericTransaction,
        reexec: u32,
        timeout: Duration,
        only_top_call: bool,
        with_log: bool,
        overrides: TraceCallOverrides,
    ) -> Result<CallTrace, ChainError> {
        let mut vm = self
            .build_call_trace_vm(&block, tx_index, reexec, &overrides)
            .await?;
        // Log index base = logs of the txs replayed before the call (those before
        // `tx_index`); on top of the block nothing is replayed and geth starts at 0.
        let preceding_txs = tx_index.unwrap_or(0);
        let log_index_base = self
            .log_index_base(block.hash(), preceding_txs, with_log)
            .await?;
        let header = overrides.effective_header.unwrap_or(block.header);
        timeout_trace_operation(timeout, move || {
            vm.trace_call_calls(
                &header,
                &transaction,
                only_top_call,
                with_log,
                log_index_base,
            )
        })
        .await
    }

    /// Traces a synthetic `eth_call`-shaped request (`debug_traceCall`) with the prestateTracer.
    /// See [`Self::trace_call_calls`] for the `tx_index`/`reexec` state-rebuild semantics.
    #[allow(clippy::too_many_arguments)]
    pub async fn trace_call_prestate(
        &self,
        block: Block,
        tx_index: Option<usize>,
        transaction: GenericTransaction,
        reexec: u32,
        timeout: Duration,
        diff_mode: bool,
        include_empty: bool,
        overrides: TraceCallOverrides,
    ) -> Result<PrestateResult, ChainError> {
        let mut vm = self
            .build_call_trace_vm(&block, tx_index, reexec, &overrides)
            .await?;
        let header = overrides.effective_header.unwrap_or(block.header);
        timeout_trace_operation(timeout, move || {
            vm.trace_call_prestate(&header, &transaction, diff_mode, include_empty)
        })
        .await
    }

    /// Traces a synthetic `eth_call`-shaped request (`debug_traceCall`) with the opcode
    /// (EIP-3155) tracer. See [`Self::trace_call_calls`] for the `tx_index`/`reexec`
    /// state-rebuild semantics.
    #[allow(clippy::too_many_arguments)]
    pub async fn trace_call_opcodes(
        &self,
        block: Block,
        tx_index: Option<usize>,
        transaction: GenericTransaction,
        reexec: u32,
        timeout: Duration,
        cfg: OpcodeTracerConfig,
        overrides: TraceCallOverrides,
    ) -> Result<OpcodeTraceResult, ChainError> {
        let mut vm = self
            .build_call_trace_vm(&block, tx_index, reexec, &overrides)
            .await?;
        let header = overrides.effective_header.unwrap_or(block.header);
        timeout_trace_operation(timeout, move || {
            vm.trace_call_opcodes(&header, &transaction, cfg)
        })
        .await
    }

    /// Builds the [`Evm`] a `debug_traceCall` runs against.
    ///
    /// For `tx_index == None` (geth's "on top of the block" default) the block's already
    /// committed post-state is read directly when present, skipping a full block
    /// re-execution. This is the common path (e.g. tracing a call on `latest`) and matches
    /// what `eth_call` does. When a specific `tx_index` is requested, or the block's state
    /// isn't stored (archive/pruned gap), the parent state is rebuilt and the block re-run
    /// up to `tx_index` (processing withdrawals only when the whole block runs), then
    /// exposed as a [`ReplayedVmDatabase`] so the override overlay can be layered on top
    /// of the replay rather than around it.
    async fn build_call_trace_vm(
        &self,
        block: &Block,
        tx_index: Option<usize>,
        reexec: u32,
        overrides: &TraceCallOverrides,
    ) -> Result<Evm, ChainError> {
        if tx_index.is_none() && self.storage.has_state_root(block.header.state_root)? {
            // Built from the real header even under a Block Override Set, so `state_root`
            // resolves; the synthetic header only feeds the EVM environment.
            let vm_db = StoreVmDatabase::new(self.storage.clone(), block.header.clone())?;
            if overrides.needs_overlay(block.header.number) {
                return Ok(self.new_overlaid_evm(
                    vm_db,
                    overrides.state.clone(),
                    block.header.number,
                )?);
            }
            return Ok(self.new_evm(vm_db)?);
        }
        // Re-execution path: `txIndex` was given, or the block's post-state is not stored
        // (archive/pruned gap). Both mean rebuilding state by replaying blocks.
        //
        // The replay must not see the State Override Set — the block's own transactions
        // really happened and have to execute against the state they really saw. So the
        // replay finishes in its own `Evm`, is materialised as a `ReplayedVmDatabase`, and
        // the overlay goes on top of that for a second `Evm` that runs only the traced
        // call. That is geth's ordering: `StateAtTransaction`, then `StateOverride.Apply`.
        let (mut vm, base_db) = self
            .rebuild_parent_state_with_db(block.header.parent_hash, reexec)
            .await?;
        vm.rerun_block(block, tx_index)?;
        // With no overlay to install there is nothing to layer over, so hand back the
        // replay's own `Evm` as this function always did. Projecting it through
        // `ReplayedVmDatabase` would work, but the projection reconstructs `storage_root`
        // from an `AccountUpdate` rather than carrying the real one (see
        // `UNMATERIALISED_STORAGE_ROOT`), and there is no reason to put the
        // override-free `txIndex` trace through an approximation it does not need.
        if !overrides.needs_overlay(block.header.number) {
            return Ok(vm);
        }
        // `get_state_transitions` diffs `current_accounts_state` against
        // `initial_accounts_state`, so this is the complete replay only while the latter
        // is still the untouched `base_db` baseline. That holds because `rerun_block` is
        // `prepare_block` plus a plain `execute_tx` loop; the drain-back that folds
        // in-block changes into `initial_accounts_state` lives in the BAL-parallel and
        // streaming-merkleizer executors, which tracing does not use. If `rerun_block`
        // ever adopts one, this returns a PARTIAL diff and traces go quietly wrong.
        //
        // There is deliberately no assertion here. A drain merges `current_accounts_state`
        // into `initial_accounts_state` and later transactions repopulate `current`, so the
        // drained and undrained states are indistinguishable from outside — any cheap
        // assert would pass in exactly the case it claims to catch. The comment is the
        // guard; keep it attached to this call.
        let replayed = ReplayedVmDatabase::new(base_db, vm.get_state_transitions()?);
        Ok(self.new_overlaid_evm(replayed, overrides.state.clone(), block.header.number)?)
    }

    /// Rebuild the parent state for a block given its parent hash, returning an `Evm`
    /// instance with all changes cached.
    ///
    /// Will re-execute all ancestor blocks whose state is not stored, up to a maximum
    /// given by `reexec`. See [`Self::rebuild_parent_state_with_db`] for the variant that
    /// also hands back the database.
    async fn rebuild_parent_state(
        &self,
        parent_hash: H256,
        reexec: u32,
    ) -> Result<Evm, ChainError> {
        Ok(self
            .rebuild_parent_state_with_db(parent_hash, reexec)
            .await?
            .0)
    }

    /// Rebuild the parent state for a block given its parent hash, returning an `Evm`
    /// instance with all changes cached, together with the [`StoreVmDatabase`] that `Evm`
    /// reads through.
    ///
    /// Will re-execute all ancestor blocks whose state is not stored, up to a maximum
    /// given by `reexec`.
    ///
    /// `build_call_trace_vm` needs that exact database instance: it carries the block-hash
    /// cache for the re-executed parents, so a freshly constructed equivalent would make
    /// `BLOCKHASH` unresolvable for those blocks.
    async fn rebuild_parent_state_with_db(
        &self,
        parent_hash: H256,
        reexec: u32,
    ) -> Result<(Evm, StoreVmDatabase), ChainError> {
        let parents = self.trace_parents(parent_hash, reexec).await?;
        self.replay_parents(parents, None)
    }

    /// The blocks to re-execute to rebuild the state of block `parent_hash`, at most
    /// `reexec` of them. Only headers are read until a stored state is found, and only the
    /// blocks to re-execute have their bodies read.
    pub async fn trace_parents(
        &self,
        parent_hash: H256,
        reexec: u32,
    ) -> Result<TraceParents, ChainError> {
        get_missing_state_parents(parent_hash, &self.storage, reexec).await
    }

    /// Re-executes `parents` over the newest stored state they lead to, returning an `Evm`
    /// holding the rebuilt state and the [`StoreVmDatabase`] it reads through
    /// (see [`Self::rebuild_parent_state_with_db`] for why that database matters). Gives
    /// up between transactions once `cancel` returns true.
    fn replay_parents(
        &self,
        parents: TraceParents,
        cancel: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<(Evm, StoreVmDatabase), ChainError> {
        // Cache block hashes for all parent blocks so we can access them during execution
        let block_hash_cache = parents
            .missing
            .iter()
            .map(|b| (b.header.number, b.hash()))
            .collect();
        // A recent head's state is read through the view other readers of it share.
        let vm_db = StoreVmDatabase::new_with_shared_state_and_block_hash_cache(
            self.storage.clone(),
            parents.base,
            block_hash_cache,
        )?;
        let mut vm = self.new_evm(vm_db.clone())?;
        // Run parents to rebuild pre-state
        for block in parents.missing.iter().rev() {
            vm.rerun_block_with_cancel(block, None, cancel)?;
        }
        Ok((vm, vm_db))
    }

    /// Traces every transaction of `block` with the callTracer, oldest to newest, after
    /// re-executing `parents`, on the calling thread. Gives up, between transactions or
    /// inside one at its next jump, once `cancelled` is set.
    pub fn trace_block_calls_with_cancel(
        &self,
        block: &Block,
        parents: TraceParents,
        only_top_call: bool,
        with_log: bool,
        cancelled: &AtomicBool,
    ) -> Result<Vec<(H256, CallTrace)>, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (mut vm, _) = self.replay_parents(parents, cancel)?;
        Ok(vm.trace_block_calls_with_cancel(block, only_top_call, with_log, cancel)?)
    }

    /// [`Self::trace_block_calls_with_cancel`] with the prestateTracer. Each transaction
    /// runs against a fresh cache over the state the ones before it left, so its trace
    /// holds only the accounts and slots it touched.
    pub fn trace_block_prestate_with_cancel(
        &self,
        block: &Block,
        parents: TraceParents,
        diff_mode: bool,
        include_empty: bool,
        cancelled: &AtomicBool,
    ) -> Result<Vec<(H256, PrestateResult)>, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (replay, base_db) = self.replay_parents(parents, cancel)?;
        let (traces, _) = trace_block_prestate_isolated(
            &self.options.r#type,
            replay,
            base_db,
            block,
            diff_mode,
            include_empty,
            cancel,
        )?;
        Ok(traces)
    }

    /// [`Self::trace_block_calls_with_cancel`] with the opcode (EIP-3155) tracer.
    pub fn trace_block_opcodes_with_cancel(
        &self,
        block: &Block,
        parents: TraceParents,
        cfg: OpcodeTracerConfig,
        cancelled: &AtomicBool,
    ) -> Result<Vec<(H256, OpcodeTraceResult)>, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (mut vm, _) = self.replay_parents(parents, cancel)?;
        Ok(vm.trace_block_opcodes_with_cancel(block, cfg, cancel)?)
    }

    /// Traces the transaction at `tx_index` of `block` with the callTracer, after
    /// re-executing `parents` and the transactions of `block` before it, on the calling
    /// thread. `log_index_base` is the [`Self::log_index_base`] of those transactions.
    /// Gives up, between transactions or inside one at its next jump, once `cancelled` is
    /// set.
    #[allow(clippy::too_many_arguments)]
    pub fn trace_transaction_calls_with_cancel(
        &self,
        block: &Block,
        tx_index: usize,
        parents: TraceParents,
        only_top_call: bool,
        with_log: bool,
        log_index_base: u64,
        cancelled: &AtomicBool,
    ) -> Result<CallTrace, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (mut vm, _) = self.replay_parents(parents, cancel)?;
        vm.rerun_block_with_cancel(block, Some(tx_index), cancel)?;
        Ok(vm.trace_tx_calls_with_cancel(
            block,
            tx_index,
            only_top_call,
            with_log,
            log_index_base,
            cancel,
        )?)
    }

    /// [`Self::trace_transaction_calls_with_cancel`] with the prestateTracer. The
    /// transaction runs against a fresh cache over the state the transactions before it
    /// left, so its trace holds only the accounts and slots it touched.
    #[allow(clippy::too_many_arguments)]
    pub fn trace_transaction_prestate_with_cancel(
        &self,
        block: &Block,
        tx_index: usize,
        parents: TraceParents,
        diff_mode: bool,
        include_empty: bool,
        cancelled: &AtomicBool,
    ) -> Result<PrestateResult, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (mut replay, base_db) = self.replay_parents(parents, cancel)?;
        replay.rerun_block_with_cancel(block, Some(tx_index), cancel)?;
        let mut vm = self.new_evm(ReplayedVmDatabase::new(
            base_db,
            replay.get_state_transitions()?,
        ))?;
        drop(replay);
        Ok(vm.trace_tx_prestate_with_cancel(block, tx_index, diff_mode, include_empty, cancel)?)
    }

    /// [`Self::trace_transaction_calls_with_cancel`] with the opcode (EIP-3155) tracer.
    pub fn trace_transaction_opcodes_with_cancel(
        &self,
        block: &Block,
        tx_index: usize,
        parents: TraceParents,
        cfg: OpcodeTracerConfig,
        cancelled: &AtomicBool,
    ) -> Result<OpcodeTraceResult, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let (mut vm, _) = self.replay_parents(parents, cancel)?;
        vm.rerun_block_with_cancel(block, Some(tx_index), cancel)?;
        Ok(vm.trace_tx_opcodes_with_cancel(block, tx_index, cfg, cancel)?)
    }

    /// Traces a synthetic `eth_call`-shaped request (`debug_traceCall`) with the
    /// callTracer over `state`, on the calling thread. A [`TraceCallState::Stored`] state
    /// also fills in a missing nonce of `transaction`, from the state the call runs on.
    /// `log_index_base` is the [`Self::log_index_base`] of the transactions re-executed
    /// before the call. Gives up, while re-executing or at the call's next jump, once
    /// `cancelled` is set.
    #[allow(clippy::too_many_arguments)]
    pub fn trace_call_calls_with_cancel(
        &self,
        state: TraceCallState,
        mut transaction: GenericTransaction,
        only_top_call: bool,
        with_log: bool,
        log_index_base: u64,
        overrides: TraceCallOverrides,
        cancelled: &AtomicBool,
    ) -> Result<CallTrace, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let header = call_env_header(&state, &overrides);
        let mut vm = self.call_trace_vm(state, &mut transaction, &overrides, cancel)?;
        Ok(vm.trace_call_calls_with_cancel(
            &header,
            &transaction,
            only_top_call,
            with_log,
            log_index_base,
            cancel,
        )?)
    }

    /// [`Self::trace_call_calls_with_cancel`] with the prestateTracer.
    pub fn trace_call_prestate_with_cancel(
        &self,
        state: TraceCallState,
        mut transaction: GenericTransaction,
        diff_mode: bool,
        include_empty: bool,
        overrides: TraceCallOverrides,
        cancelled: &AtomicBool,
    ) -> Result<PrestateResult, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let header = call_env_header(&state, &overrides);
        let mut vm = self.call_trace_vm(state, &mut transaction, &overrides, cancel)?;
        Ok(vm.trace_call_prestate_with_cancel(
            &header,
            &transaction,
            diff_mode,
            include_empty,
            cancel,
        )?)
    }

    /// [`Self::trace_call_calls_with_cancel`] with the opcode (EIP-3155) tracer.
    pub fn trace_call_opcodes_with_cancel(
        &self,
        state: TraceCallState,
        mut transaction: GenericTransaction,
        cfg: OpcodeTracerConfig,
        overrides: TraceCallOverrides,
        cancelled: &AtomicBool,
    ) -> Result<OpcodeTraceResult, ChainError> {
        let check = cancel_check(cancelled);
        let cancel: Option<&(dyn Fn() -> bool + Sync)> = Some(&check);
        let header = call_env_header(&state, &overrides);
        let mut vm = self.call_trace_vm(state, &mut transaction, &overrides, cancel)?;
        Ok(vm.trace_call_opcodes_with_cancel(&header, &transaction, cfg, cancel)?)
    }

    /// The [`Evm`] a `debug_traceCall` runs in over `state`, as [`Self::build_call_trace_vm`]
    /// builds it, on the calling thread.
    ///
    /// A stored state is read through the view its readers share ([`StoreVmDatabase::new_with_state_view`]),
    /// and a missing nonce of `transaction` is read from it before the EVM's own cache
    /// exists, so the read leaves no account behind for a prestate trace to report. The EVM
    /// checks a frame transaction's nonce, so it fills that in itself, from the state the
    /// call runs on, overrides included. A replayed state is rebuilt giving up between
    /// transactions once `cancel` returns true, and the state overrides are laid over the
    /// replay's result, never under it.
    fn call_trace_vm(
        &self,
        state: TraceCallState,
        transaction: &mut GenericTransaction,
        overrides: &TraceCallOverrides,
        cancel: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Evm, ChainError> {
        match state {
            TraceCallState::Stored(header) => {
                let base_block_number = header.number;
                // Built from the real header even under a Block Override Set, so the state
                // root resolves; the synthetic header only feeds the EVM environment.
                let vm_db = StoreVmDatabase::new_with_state_view(self.storage.clone(), header)?;
                if transaction.nonce.is_none() && !transaction.is_frame() {
                    transaction.nonce = vm_db
                        .get_account_state(transaction.from)?
                        .map(|account| account.nonce);
                }
                if overrides.needs_overlay(base_block_number) {
                    return Ok(self.new_overlaid_evm(
                        vm_db,
                        overrides.state.clone(),
                        base_block_number,
                    )?);
                }
                Ok(self.new_evm(vm_db)?)
            }
            TraceCallState::Replayed {
                block,
                tx_index,
                parents,
            } => {
                let (mut vm, base_db) = self.replay_parents(parents, cancel)?;
                vm.rerun_block_with_cancel(&block, tx_index, cancel)?;
                if !overrides.needs_overlay(block.header.number) {
                    return Ok(vm);
                }
                // A complete diff of the replay only while `rerun_block_with_cancel` stays a
                // plain transaction loop; see the same step in `build_call_trace_vm`.
                let replayed = ReplayedVmDatabase::new(base_db, vm.get_state_transitions()?);
                Ok(self.new_overlaid_evm(replayed, overrides.state.clone(), block.header.number)?)
            }
        }
    }
}

/// The header the EVM environment of a `debug_traceCall` over `state` is built from: the
/// Block Override Set's synthetic one when given, otherwise the block's own.
fn call_env_header(state: &TraceCallState, overrides: &TraceCallOverrides) -> BlockHeader {
    overrides
        .effective_header
        .clone()
        .unwrap_or_else(|| state.header().clone())
}

/// The block's parent state with the changes of the transactions traced so far.
type LayeredState = ReplayedVmDatabase<StoreVmDatabase>;

/// Traces every transaction of `block` with the prestateTracer. `replay` holds the
/// block's parent state over `base_db`, as [`Blockchain::replay_parents`] returns them.
///
/// Each transaction runs on a fresh cache over that state changed by the block's system
/// calls and the transactions before it, held as a [`ReplayedVmDatabase`] that takes each
/// transaction's changes as it finishes. A transaction's trace therefore holds exactly the
/// accounts and slots it loaded, never ones an earlier transaction left in a shared cache,
/// and no transaction copies the state the earlier ones built. Also returns that database
/// after the last transaction.
fn trace_block_prestate_isolated(
    blockchain_type: &BlockchainType,
    mut replay: Evm,
    base_db: StoreVmDatabase,
    block: &Block,
    diff_mode: bool,
    include_empty: bool,
    cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<(Vec<(H256, PrestateResult)>, LayeredState), EvmError> {
    // The block's system calls, which run before its first transaction.
    replay.rerun_block_with_cancel(block, Some(0), cancel)?;
    let mut state = ReplayedVmDatabase::new(base_db, replay.get_state_transitions()?);
    drop(replay);
    let mut traces = Vec::with_capacity(block.body.transactions.len());
    for (index, tx) in block.body.transactions.iter().enumerate() {
        if cancel.is_some_and(|cancelled| cancelled()) {
            return Err(EvmError::Custom("execution cancelled".to_string()));
        }
        let mut vm = new_evm(blockchain_type, state.clone())?;
        let trace =
            vm.trace_tx_prestate_with_cancel(block, index, diff_mode, include_empty, cancel)?;
        let updates = vm.get_state_transitions()?;
        // The `Evm` holds a clone of `state`; dropping it first lets `extend` change the
        // maps in place instead of copying them.
        drop(vm);
        state.extend(updates);
        traces.push((tx.hash(&NativeCrypto), trace));
    }
    Ok((traces, state))
}

/// Returns a list of all the parent blocks (starting from parent hash) who's state we don't have stored.
/// The list will be sorted from newer to older
/// We might be missing this state due to using batch execute or other methods while syncing the chain
/// If we are not able to find a parent block with state after going through the amount of blocks given by `reexec` an error will be returned
///
/// Each block's header is read first: the block whose state is stored ends the walk on
/// its header alone, and only the blocks to re-execute have their bodies read.
async fn get_missing_state_parents(
    mut parent_hash: H256,
    store: &Store,
    reexec: u32,
) -> Result<TraceParents, ChainError> {
    let mut missing_state_parents = Vec::new();
    loop {
        if missing_state_parents.len() > reexec as usize {
            return Err(ChainError::Custom(
                "Exceeded max amount of blocks to re-execute for tracing".to_string(),
            ));
        }
        let Some(header) = store.get_block_header_by_hash(parent_hash)? else {
            return Err(ChainError::Custom("Parent Block not Found".to_string()));
        };
        if store.has_state_root(header.state_root)? {
            return Ok(TraceParents {
                base: header,
                missing: missing_state_parents,
            });
        }
        let Some(body) = store.get_block_body_by_hash(parent_hash).await? else {
            return Err(ChainError::Custom("Parent Block not Found".to_string()));
        };
        parent_hash = header.parent_hash;
        // Add parent to re-execute list
        missing_state_parents.push(Block::new(header, body));
    }
}

/// Runs the given evm trace operation, aborting if it takes more than the time given by `tiemout`
async fn timeout_trace_operation<O, T>(timeout: Duration, operation: O) -> Result<T, ChainError>
where
    O: FnOnce() -> Result<T, EvmError> + Send + 'static,
    T: Send + 'static,
{
    Ok(
        tokio::time::timeout(timeout, tokio::task::spawn_blocking(operation))
            .await
            .map_err(|_| ChainError::Custom("Tracing Timeout".to_string()))?
            .map_err(|_| ChainError::Custom("Unexpected Runtime Error".to_string()))??,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use bytes::Bytes;
    use ethrex_common::{
        U256,
        types::{BlockBody, EIP1559Transaction, Genesis, GenesisAccount, Transaction, TxKind},
    };
    use ethrex_storage::EngineType;
    use std::sync::atomic::AtomicUsize;

    const SENDER: Address = Address::repeat_byte(0x5e);
    const COINBASE: Address = Address::repeat_byte(0xcb);
    const RECIPIENT: Address = Address::repeat_byte(0xe1);
    /// With 64 bytes of calldata `SSTORE(calldata[0..32], calldata[32..64])`, otherwise
    /// returns `SLOAD(calldata[0..32])`; holds slot 1.
    const SLOTS: Address = Address::repeat_byte(0xc1);
    /// `SSTORE(0, 1)`, then `REVERT`.
    const REVERTER: Address = Address::repeat_byte(0xc3);
    /// `SELFDESTRUCT(0xbe)`; holds slot 0 and a balance.
    const DESTRUCTIBLE: Address = Address::repeat_byte(0xc4);
    /// `JUMPDEST; PUSH1 0; JUMP`, forever.
    const LOOP: Address = Address::repeat_byte(0xc5);

    fn word(n: u64) -> [u8; 32] {
        H256::from_low_u64_be(n).0
    }

    fn contract(code: &str, storage: &[(u64, u64)], balance: u64) -> GenesisAccount {
        GenesisAccount {
            code: Bytes::from(bytes(code)),
            storage: storage
                .iter()
                .map(|(key, value)| (U256::from(*key), U256::from(*value)))
                .collect(),
            balance: U256::from(balance),
            nonce: 1,
        }
    }

    /// A store at the test genesis with the contracts above, Cancun and later forks
    /// dropped when `pre_cancun`, so `SELFDESTRUCT` deletes an existing account.
    async fn store(pre_cancun: bool) -> (Store, BlockHeader) {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/genesis/l1.json");
        let mut genesis = Genesis::try_from(path.as_path()).unwrap();
        if pre_cancun {
            genesis.config.cancun_time = None;
            genesis.config.prague_time = None;
            genesis.config.osaka_time = None;
        }
        genesis.alloc.insert(
            SENDER,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(21)),
                nonce: 0,
            },
        );
        genesis.alloc.insert(
            SLOTS,
            contract(
                "366040146013576000355460005260206000f35b6020356000355500",
                &[(1, 5)],
                0,
            ),
        );
        genesis
            .alloc
            .insert(REVERTER, contract("600160005560006000fd", &[], 0));
        genesis
            .alloc
            .insert(DESTRUCTIBLE, contract("60beff", &[(0, 7)], 1_000));
        genesis.alloc.insert(LOOP, contract("5b600056", &[], 0));
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let header = store.get_block_header(0).unwrap().unwrap();
        (store, header)
    }

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    fn tx(nonce: u64, to: TxKind, value: u64, data: Vec<u8>, gas: u64) -> Transaction {
        let tx = EIP1559Transaction {
            chain_id: 9,
            nonce,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 1_000_000_000,
            gas_limit: gas,
            to,
            value: U256::from(value),
            data: Bytes::from(data),
            ..Default::default()
        };
        tx.sender_cache.set(SENDER).unwrap();
        Transaction::EIP1559Transaction(tx)
    }

    fn new_block(parent: &BlockHeader, pre_cancun: bool, transactions: Vec<Transaction>) -> Block {
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            timestamp: parent.timestamp + 12,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(7),
            coinbase: COINBASE,
            parent_beacon_block_root: (!pre_cancun).then(|| H256::repeat_byte(0x99)),
            excess_blob_gas: (!pre_cancun).then_some(0),
            blob_gas_used: (!pre_cancun).then_some(0),
            ..Default::default()
        };
        Block::new(
            header,
            BlockBody {
                transactions,
                ..Default::default()
            },
        )
    }

    /// Account creation by transfer, an overwrite and a new slot, a read of the slot an
    /// earlier transaction wrote, a revert, a self-destruct, a transfer to the destroyed
    /// address, a contract creation, a slot cleared, and a read of a slot written before
    /// another slot of the same account changed.
    fn mixed_block(parent: &BlockHeader, pre_cancun: bool) -> Block {
        let store_call = |nonce, slot: u64, value: u64| {
            tx(
                nonce,
                TxKind::Call(SLOTS),
                0,
                [word(slot), word(value)].concat(),
                100_000,
            )
        };
        let read_call =
            |nonce, slot: u64| tx(nonce, TxKind::Call(SLOTS), 0, word(slot).to_vec(), 100_000);
        new_block(
            parent,
            pre_cancun,
            vec![
                tx(0, TxKind::Call(RECIPIENT), 1, vec![], 21_000),
                store_call(1, 1, 9),
                store_call(2, 2, 4),
                read_call(3, 1),
                tx(4, TxKind::Call(REVERTER), 0, vec![], 100_000),
                tx(5, TxKind::Call(DESTRUCTIBLE), 0, vec![], 100_000),
                tx(6, TxKind::Call(DESTRUCTIBLE), 3, vec![], 100_000),
                tx(7, TxKind::Create, 0, bytes("602a60005560006000f3"), 200_000),
                store_call(8, 1, 0),
                read_call(9, 2),
            ],
        )
    }

    fn render(result: &PrestateResult) -> String {
        format!("{result:?}")
    }

    /// Transaction `index` of `block` traced alone, on a fresh cache over the state the
    /// block's system calls and earlier transactions left on top of `parent`.
    fn traced_alone(
        blockchain: &Blockchain,
        parent: &BlockHeader,
        block: &Block,
        index: usize,
        diff_mode: bool,
        include_empty: bool,
    ) -> PrestateResult {
        let base = StoreVmDatabase::new(blockchain.storage.clone(), parent.clone()).unwrap();
        let mut replay = blockchain.new_evm(base.clone()).unwrap();
        replay.rerun_block(block, Some(index)).unwrap();
        let replayed = ReplayedVmDatabase::new(base, replay.get_state_transitions().unwrap());
        let mut vm = blockchain.new_evm(replayed).unwrap();
        vm.trace_tx_prestate(block, index, diff_mode, include_empty)
            .unwrap()
    }

    /// Each transaction's prestate trace in a block trace SHALL equal that transaction
    /// traced alone on a fresh cache at its pre-state, in diff and non-diff modes, both
    /// with Cancun's `SELFDESTRUCT` and with the one that deletes accounts.
    #[tokio::test]
    async fn block_prestate_traces_match_each_transaction_traced_alone() {
        for pre_cancun in [false, true] {
            let (store, genesis) = store(pre_cancun).await;
            let blockchain = Blockchain::default_with_store(store);
            let block = mixed_block(&genesis, pre_cancun);
            for (diff_mode, include_empty) in [(false, false), (false, true), (true, false)] {
                let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
                let traces = blockchain
                    .trace_block_prestate_with_cancel(
                        &block,
                        parents,
                        diff_mode,
                        include_empty,
                        &AtomicBool::new(false),
                    )
                    .unwrap();
                assert_eq!(traces.len(), block.body.transactions.len());
                for (index, (hash, trace)) in traces.iter().enumerate() {
                    assert_eq!(*hash, block.body.transactions[index].hash(&NativeCrypto));
                    let alone = traced_alone(
                        &blockchain,
                        &genesis,
                        &block,
                        index,
                        diff_mode,
                        include_empty,
                    );
                    assert_eq!(
                        render(trace),
                        render(&alone),
                        "pre_cancun {pre_cancun}, diff {diff_mode}, include_empty \
                         {include_empty}, tx {index}"
                    );
                }
            }
        }
    }

    /// The changes the block trace layers transaction by transaction SHALL add up to the
    /// block's own: applied to the parent state they give the root a plain re-execution
    /// of the block gives.
    #[tokio::test]
    async fn layered_transaction_changes_add_up_to_the_block() {
        for pre_cancun in [false, true] {
            let (store, genesis) = store(pre_cancun).await;
            let blockchain = Blockchain::default_with_store(store.clone());
            let block = mixed_block(&genesis, pre_cancun);
            let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
            let (replay, base_db) = blockchain.replay_parents(parents, None).unwrap();
            let (_, state) = trace_block_prestate_isolated(
                &blockchain.options.r#type,
                replay,
                base_db,
                &block,
                false,
                false,
                None,
            )
            .unwrap();
            let layered = store
                .apply_account_updates_batch(genesis.hash(), &state.updates_vec())
                .unwrap()
                .unwrap()
                .state_trie_hash;

            let base = StoreVmDatabase::new(store.clone(), genesis.clone()).unwrap();
            let mut vm = blockchain.new_evm(base).unwrap();
            vm.rerun_block(&block, None).unwrap();
            let whole = store
                .apply_account_updates_batch(genesis.hash(), &vm.get_state_transitions().unwrap())
                .unwrap()
                .unwrap()
                .state_trie_hash;
            assert_eq!(layered, whole, "pre_cancun {pre_cancun}");
            assert_ne!(layered, genesis.state_root);
        }
    }

    /// A non-diff block trace SHALL NOT report, for a transaction, the accounts only an
    /// earlier transaction touched, which a cache shared across the block does; and in
    /// diff mode, which that shared cache already filters, both SHALL agree.
    #[tokio::test]
    async fn accounts_of_earlier_transactions_stay_out_of_later_traces() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store);
        let block = mixed_block(&genesis, false);
        let genesis_hash = genesis.hash();
        let shared_cache = async |diff_mode| {
            let parents = blockchain.trace_parents(genesis_hash, 0).await.unwrap();
            let (mut vm, _) = blockchain.replay_parents(parents, None).unwrap();
            vm.trace_block_prestate(&block, diff_mode, false).unwrap()
        };
        let isolated = async |diff_mode| {
            let parents = blockchain.trace_parents(genesis_hash, 0).await.unwrap();
            blockchain
                .trace_block_prestate_with_cancel(
                    &block,
                    parents,
                    diff_mode,
                    false,
                    &AtomicBool::new(false),
                )
                .unwrap()
        };
        let accounts = |result: &PrestateResult| match result {
            PrestateResult::Prestate(trace) => trace.keys().copied().collect::<Vec<_>>(),
            PrestateResult::Diff(_) => unreachable!(),
        };
        let shared = shared_cache(false).await;
        let own = isolated(false).await;
        // The read of the slot an earlier transaction wrote.
        let read = 3;
        assert!(accounts(&shared[read].1).contains(&RECIPIENT));
        assert!(!accounts(&own[read].1).contains(&RECIPIENT));
        assert!(!accounts(&own[read].1).contains(&REVERTER));
        assert!(accounts(&own[read].1).contains(&SLOTS));
        let PrestateResult::Prestate(trace) = &own[read].1 else {
            unreachable!()
        };
        assert_eq!(
            trace[&SLOTS].storage.get(&H256::from_low_u64_be(1)),
            Some(&H256::from_low_u64_be(9)),
            "the slot holds what the earlier transaction wrote"
        );

        let shared = shared_cache(true).await;
        let own = isolated(true).await;
        for (index, ((_, shared), (_, own))) in shared.iter().zip(&own).enumerate() {
            assert_eq!(render(shared), render(own), "tx {index}");
        }
    }

    /// A block trace SHALL give up before the next transaction once its flag is set, and
    /// inside a transaction at its next jump.
    #[tokio::test]
    async fn cancelled_traces_give_up() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store);
        let block = mixed_block(&genesis, false);
        let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
        let cancelled = AtomicBool::new(true);
        assert!(
            blockchain
                .trace_block_prestate_with_cancel(&block, parents, false, false, &cancelled)
                .is_err()
        );
        let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
        assert!(
            blockchain
                .trace_block_calls_with_cancel(&block, parents, false, false, &cancelled)
                .is_err()
        );
        let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
        assert!(
            blockchain
                .trace_block_opcodes_with_cancel(
                    &block,
                    parents,
                    OpcodeTracerConfig::default(),
                    &cancelled,
                )
                .is_err()
        );

        // One transaction that loops until its gas runs out: the check before it passes,
        // the first one at a jump does not.
        let looping = new_block(
            &genesis,
            false,
            vec![tx(0, TxKind::Call(LOOP), 0, vec![], 16_000_000)],
        );
        let checks = AtomicUsize::new(0);
        let check = || checks.fetch_add(1, Ordering::Relaxed) >= 1;
        let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
        let (mut vm, _) = blockchain.replay_parents(parents, None).unwrap();
        assert!(
            vm.trace_block_calls_with_cancel(&looping, false, false, Some(&check))
                .is_err()
        );
        assert_eq!(checks.load(Ordering::Relaxed), 2);
    }

    /// A call from `from` to `to` with `input`, as `debug_traceCall` takes it.
    fn call(from: Address, to: TxKind, input: Vec<u8>, nonce: Option<u64>) -> GenericTransaction {
        GenericTransaction {
            from,
            to,
            input: Bytes::from(input),
            nonce,
            gas: Some(1_000_000),
            ..Default::default()
        }
    }

    /// Each transaction traced on its own on the calling thread SHALL give the entry the
    /// whole-block trace gives it, with every tracer.
    #[tokio::test]
    async fn transaction_traces_with_cancel_match_the_block_traces() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store);
        let block = mixed_block(&genesis, false);
        let not_cancelled = AtomicBool::new(false);
        let parents = || async { blockchain.trace_parents(genesis.hash(), 0).await.unwrap() };
        let calls = blockchain
            .trace_block_calls_with_cancel(&block, parents().await, false, true, &not_cancelled)
            .unwrap();
        let prestates = blockchain
            .trace_block_prestate_with_cancel(&block, parents().await, true, false, &not_cancelled)
            .unwrap();
        let opcodes = blockchain
            .trace_block_opcodes_with_cancel(
                &block,
                parents().await,
                OpcodeTracerConfig::default(),
                &not_cancelled,
            )
            .unwrap();
        // Logs emitted before each transaction, for its block-absolute log indices.
        let mut log_index_base = 0;
        for index in 0..block.body.transactions.len() {
            let call = blockchain
                .trace_transaction_calls_with_cancel(
                    &block,
                    index,
                    parents().await,
                    false,
                    true,
                    log_index_base,
                    &not_cancelled,
                )
                .unwrap();
            assert_eq!(
                format!("{call:?}"),
                format!("{:?}", calls[index].1),
                "{index}"
            );
            log_index_base += call.iter().flat_map(|frame| frame.logs.iter()).count() as u64;
            let prestate = blockchain
                .trace_transaction_prestate_with_cancel(
                    &block,
                    index,
                    parents().await,
                    true,
                    false,
                    &not_cancelled,
                )
                .unwrap();
            assert_eq!(render(&prestate), render(&prestates[index].1), "{index}");
            let opcode = blockchain
                .trace_transaction_opcodes_with_cancel(
                    &block,
                    index,
                    parents().await,
                    OpcodeTracerConfig::default(),
                    &not_cancelled,
                )
                .unwrap();
            assert_eq!(
                format!("{opcode:?}"),
                format!("{:?}", opcodes[index].1),
                "{index}"
            );
        }
    }

    /// A call traced on the calling thread SHALL give what the async entry points give, on
    /// a stored state and on a replayed one, with and without overrides. On a stored state
    /// a missing nonce SHALL be the one the state holds for the sender.
    #[tokio::test]
    async fn call_traces_with_cancel_match_the_async_traces() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store);
        let block = mixed_block(&genesis, false);
        let not_cancelled = AtomicBool::new(false);
        // A creation from SLOTS, whose nonce in the genesis state is 1.
        let create = |nonce| call(SLOTS, TxKind::Create, bytes("602a60005560006000f3"), nonce);
        let read = |nonce| call(SENDER, TxKind::Call(SLOTS), word(1).to_vec(), nonce);
        let on_genesis = Block::new(genesis.clone(), BlockBody::default());
        let overrides = TraceCallOverrides {
            state: Arc::new(BTreeMap::from([(
                SLOTS,
                StateOverride {
                    storage_mode: crate::vm::StorageMode::Diff(BTreeMap::from([(
                        H256::from_low_u64_be(1),
                        U256::from(77),
                    )])),
                    ..Default::default()
                },
            )])),
            effective_header: None,
        };
        for overrides in [TraceCallOverrides::default(), overrides] {
            let stored = |transaction| {
                blockchain
                    .trace_call_calls_with_cancel(
                        TraceCallState::Stored(genesis.clone()),
                        transaction,
                        false,
                        true,
                        0,
                        overrides.clone(),
                        &not_cancelled,
                    )
                    .unwrap()
            };
            let filled = stored(create(None));
            assert_eq!(
                format!("{filled:?}"),
                format!("{:?}", stored(create(Some(1))))
            );
            for transaction in [create(Some(1)), read(Some(0))] {
                let expected = blockchain
                    .trace_call_calls(
                        on_genesis.clone(),
                        None,
                        transaction.clone(),
                        0,
                        Duration::from_secs(60),
                        false,
                        true,
                        overrides.clone(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    format!("{:?}", stored(transaction)),
                    format!("{expected:?}")
                );
            }
            let expected = blockchain
                .trace_call_prestate(
                    on_genesis.clone(),
                    None,
                    read(Some(0)),
                    0,
                    Duration::from_secs(60),
                    false,
                    false,
                    overrides.clone(),
                )
                .await
                .unwrap();
            let prestate = blockchain
                .trace_call_prestate_with_cancel(
                    TraceCallState::Stored(genesis.clone()),
                    read(None),
                    false,
                    false,
                    overrides.clone(),
                    &not_cancelled,
                )
                .unwrap();
            assert_eq!(render(&prestate), render(&expected));
            for tx_index in [None, Some(0), Some(4)] {
                let expected = blockchain
                    .trace_call_opcodes(
                        block.clone(),
                        tx_index,
                        read(Some(9)),
                        0,
                        Duration::from_secs(60),
                        OpcodeTracerConfig::default(),
                        overrides.clone(),
                    )
                    .await
                    .unwrap();
                let replayed = blockchain
                    .trace_call_opcodes_with_cancel(
                        TraceCallState::Replayed {
                            block: Box::new(block.clone()),
                            tx_index,
                            parents: blockchain.trace_parents(genesis.hash(), 0).await.unwrap(),
                        },
                        read(Some(9)),
                        OpcodeTracerConfig::default(),
                        overrides.clone(),
                        &not_cancelled,
                    )
                    .unwrap();
                assert_eq!(
                    format!("{replayed:?}"),
                    format!("{expected:?}"),
                    "{tx_index:?}"
                );
            }
        }
    }

    /// A raised flag SHALL stop a single transaction's trace while it re-executes the
    /// transactions before it, and a call's trace at its first jump.
    #[tokio::test]
    async fn cancelled_transaction_and_call_traces_give_up() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store);
        let block = mixed_block(&genesis, false);
        let cancelled = AtomicBool::new(true);
        let parents = || async { blockchain.trace_parents(genesis.hash(), 0).await.unwrap() };
        assert!(
            blockchain
                .trace_transaction_calls_with_cancel(
                    &block,
                    3,
                    parents().await,
                    false,
                    false,
                    0,
                    &cancelled
                )
                .is_err()
        );
        assert!(
            blockchain
                .trace_transaction_prestate_with_cancel(
                    &block,
                    3,
                    parents().await,
                    false,
                    false,
                    &cancelled
                )
                .is_err()
        );
        assert!(
            blockchain
                .trace_transaction_opcodes_with_cancel(
                    &block,
                    3,
                    parents().await,
                    OpcodeTracerConfig::default(),
                    &cancelled
                )
                .is_err()
        );
        let looping = || call(SENDER, TxKind::Call(LOOP), vec![], None);
        assert!(
            blockchain
                .trace_call_calls_with_cancel(
                    TraceCallState::Stored(genesis.clone()),
                    looping(),
                    false,
                    false,
                    0,
                    TraceCallOverrides::default(),
                    &cancelled,
                )
                .is_err()
        );
        assert!(
            blockchain
                .trace_call_prestate_with_cancel(
                    TraceCallState::Stored(genesis.clone()),
                    looping(),
                    false,
                    false,
                    TraceCallOverrides::default(),
                    &cancelled,
                )
                .is_err()
        );
        assert!(
            blockchain
                .trace_call_opcodes_with_cancel(
                    TraceCallState::Replayed {
                        block: Box::new(block.clone()),
                        tx_index: Some(3),
                        parents: parents().await,
                    },
                    looping(),
                    OpcodeTracerConfig::default(),
                    TraceCallOverrides::default(),
                    &cancelled,
                )
                .is_err()
        );
        // Not cancelled, the looping call runs until its gas runs out.
        let not_cancelled = AtomicBool::new(false);
        let trace = blockchain
            .trace_call_calls_with_cancel(
                TraceCallState::Stored(genesis.clone()),
                looping(),
                false,
                false,
                0,
                TraceCallOverrides::default(),
                &not_cancelled,
            )
            .unwrap();
        assert_eq!(trace[0].error.as_deref(), Some("out of gas"));
    }

    /// The walk back to a stored state SHALL stop at the newest block whose state is
    /// stored without reading its body, and SHALL read the body of every block to
    /// re-execute.
    #[tokio::test]
    async fn the_walk_to_a_stored_state_reads_only_the_bodies_it_replays() {
        let (store, genesis) = store(false).await;
        let blockchain = Blockchain::default_with_store(store.clone());
        // Block 1 is stored without its state: tracing block 2 re-executes it.
        let first = mixed_block(&genesis, false);
        store.add_block(first.clone()).await.unwrap();
        let parents = blockchain.trace_parents(first.hash(), 4).await.unwrap();
        assert_eq!(parents.base.hash(), genesis.hash());
        assert_eq!(parents.missing.len(), 1);
        assert_eq!(parents.missing[0].hash(), first.hash());
        assert_eq!(parents.missing[0].body, first.body);
        // The genesis body is never needed, so a store without it still answers.
        let parents = blockchain.trace_parents(genesis.hash(), 0).await.unwrap();
        assert!(parents.missing.is_empty());
        assert!(blockchain.trace_parents(first.hash(), 0).await.is_err());
        assert!(
            blockchain
                .trace_parents(H256::repeat_byte(0x42), 4)
                .await
                .is_err()
        );
    }
}
