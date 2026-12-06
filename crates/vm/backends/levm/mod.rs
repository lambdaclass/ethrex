pub mod db;
mod tracing;

use super::{
    BlockExecutionResult, ExecutionGasCap, FrameValidationOutcome, TxGasBreakdown,
    compute_burned_fees,
};
use crate::system_contracts::{
    AMSTERDAM_REQUEST_PREDEPLOYS, BEACON_ROOTS_ADDRESS, BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    BUILDER_EXIT_CONTRACT_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    EXPIRY_VERIFIER_PREDEPLOY, EXPIRY_VERIFIER_RUNTIME_BYTECODE, HISTORY_STORAGE_ADDRESS,
    PRAGUE_SYSTEM_CONTRACTS, SYSTEM_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
};
use crate::{EvmError, ExecutionResult, SimulationTxError};
use bytes::Bytes;
use ethrex_common::H256;
#[cfg(feature = "rayon")]
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::constants::EMPTY_TRIE_HASH;
#[cfg(any(feature = "rayon", test))]
use ethrex_common::seeded_hash::SeededHashMap;
#[cfg(feature = "rayon")]
use ethrex_common::seeded_hash::SeededHashSet;
#[cfg(feature = "rayon")]
use ethrex_common::types::TxType;
use ethrex_common::types::block_access_list::BlockAccessList;
#[cfg(feature = "rayon")]
use ethrex_common::types::block_access_list::{
    AccountChanges, BalAddressIndex, find_exact_change_balance, find_exact_change_code,
    find_exact_change_nonce, find_exact_change_storage, has_exact_change_balance,
    has_exact_change_code, has_exact_change_nonce, has_exact_change_storage,
};
use ethrex_common::types::fee_config::FeeConfig;
use ethrex_common::types::{AuthorizationTuple, EIP7702Transaction};
use ethrex_common::types::{Code, InitcodeBuffer};
#[cfg(feature = "rayon")]
use ethrex_common::types::{ReceiptsTrieBuilder, bloom_from_logs};
#[cfg(feature = "rayon")]
use ethrex_common::utils::u256_from_big_endian_const;
use ethrex_common::{
    Address, Bloom, U256,
    types::{
        AccessList, AccountUpdate, Block, BlockHeader, EIP1559Transaction, Fork, FrameReceipt,
        GWEI_TO_WEI, GenericTransaction, INITIAL_BASE_FEE, Log, Receipt, Transaction, TxKind,
        Withdrawal, requests::Requests,
    },
};
#[cfg(feature = "rayon")]
use ethrex_common::{
    BigEndianHash, constants::AMSTERDAM_MAX_CODE_SIZE, validate_bal_code_sizes,
    validate_block_access_list_size, validate_header_bal_indices,
};
use ethrex_crypto::Crypto;
use ethrex_crypto::NativeCrypto;
use ethrex_levm::EVMConfig;
use ethrex_levm::StatelessValidator;
use ethrex_levm::account::AccountStatus;
use ethrex_levm::call_frame::Stack;
use ethrex_levm::constants::{
    POST_OSAKA_GAS_LIMIT_CAP, STACK_LIMIT, SYS_CALL_GAS_LIMIT, TX_MAX_GAS_LIMIT_AMSTERDAM,
};
#[cfg(not(any(feature = "rayon", test)))]
use ethrex_levm::db::gen_db::BlockEnvReads;
use ethrex_levm::db::gen_db::{AccountSnapshot, GeneralizedDatabase};
#[cfg(any(feature = "rayon", test))]
use ethrex_levm::db::gen_db::{BlockEnvReads, TxReads};
#[cfg(feature = "rayon")]
use ethrex_levm::db::gen_db::{
    LazyBalCursor, TxTouched, code_from_bal, post_value_at_or_before,
    seed_one_address_info_from_bal,
};
#[cfg(feature = "rayon")]
use ethrex_levm::db::{Database, gen_db::CacheDB};
use ethrex_levm::errors::{InternalError, TxValidationError};
use ethrex_levm::memory::Memory;
#[cfg(feature = "perf_opcode_timings")]
use ethrex_levm::timings::{OPCODE_TIMINGS, PRECOMPILES_TIMINGS};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::utils::get_base_fee_per_blob_gas;
use ethrex_levm::utils::intrinsic_gas_floor;
use ethrex_levm::validation_observer::FrameSimViolation;
use ethrex_levm::vm::{Substate, VMType};
use ethrex_levm::{
    Environment,
    errors::{ExecutionReport, TxResult, VMError},
    vm::VM,
};
#[cfg(feature = "rayon")]
use rayon::iter::{IntoParallelIterator, ParallelIterator};
#[cfg(feature = "rayon")]
use rayon::slice::ParallelSlice;
#[cfg(feature = "rayon")]
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::min;
use std::sync::Arc;
#[cfg(feature = "rayon")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Tracing target of the per-block event that names the executor chosen for a block
/// (`path`: `parallel` or `sequential`) and, for the sequential one, the first
/// condition that ruled parallel out (`reason`). Test runners turn it on to report
/// the choice; a node logs it only when that target is enabled at debug level.
pub const BAL_EXECUTION_TARGET: &str = "ethrex_vm::bal_execution";

/// The first condition, in gate order, that keeps a block off the parallel executor,
/// or `None` when it runs there. `disabled` covers every caller that turns parallel
/// off: `--no-bal-parallel-exec`, and witness collection.
fn sequential_execution_reason(
    has_access_list: bool,
    is_amsterdam: bool,
    bal_parallel_exec_enabled: bool,
) -> Option<&'static str> {
    if !cfg!(feature = "rayon") {
        return Some("no-rayon");
    }
    if !has_access_list {
        return Some("no-access-list");
    }
    if !is_amsterdam {
        return Some("pre-amsterdam");
    }
    if !bal_parallel_exec_enabled {
        return Some("disabled");
    }
    None
}

/// Returns `true` when LEVM will run sequential execution rather than the BAL parallel
/// executor for this block configuration.
pub fn will_run_sequential(
    has_access_list: bool,
    is_amsterdam: bool,
    bal_parallel_exec_enabled: bool,
) -> bool {
    sequential_execution_reason(has_access_list, is_amsterdam, bal_parallel_exec_enabled).is_some()
}

/// Accounts per task in [`LEVM::warm_block_from_bal`]. Small enough that the first
/// warmed states and code reach the executor within a few point reads, large enough
/// to keep the per-chunk batch read worthwhile.
#[cfg(feature = "rayon")]
const BAL_WARM_CHUNK_ACCOUNTS: usize = 64;

/// Block access lists with at most this many accounts are warmed on the calling
/// thread instead of the pool, see [`LEVM::warm_block_from_bal`].
#[cfg(feature = "rayon")]
const BAL_WARM_INLINE_ACCOUNTS: usize = 2 * BAL_WARM_CHUNK_ACCOUNTS;

/// Bounds the lazy Amsterdam BAL warmer pool so it keeps high NVMe queue depth without spawning
/// 24-32+ idle Rayon spin-wait threads on hybrid NUCs or high-core servers (`prefetch_accounts_batched`
/// already fans out across the shared `shard-read` pool, while BAL-sized `prefetch_codes` chunks
/// of `<= 64` hashes run via the Rayon point-read path).
#[cfg(feature = "rayon")]
fn bal_warm_pool_threads(fast_cpus: usize) -> usize {
    fast_cpus.clamp(4, 16)
}

#[cfg(feature = "rayon")]
fn warn_contained(msg: impl FnOnce()) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(msg)) {
        dispose_panic_payload(payload);
    }
}

/// Thread pool for [`LEVM::warm_block_from_bal`].
///
/// Warming is a stream of batched account/code reads that block on storage rather than CPU.
/// Running it on a dedicated pool isolated from global Rayon avoids competing with parallel
/// transaction execution, while bounding the pool to `fast_cpus.clamp(4, 16)` avoids excess
/// idle Rayon spin-wait threads since `prefetch_accounts_batched` fans out across the shared
/// `shard-read` pool and BAL-sized `prefetch_codes` chunks (`<= 64` hashes) run on Rayon.
#[cfg(feature = "rayon")]
fn bal_warm_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = bal_warm_pool_threads(ethrex_common::utils::effective_fast_cpus());
        match rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("bal-warmer-{i}"))
            .build()
        {
            Ok(pool) => Some(pool),
            Err(err) => {
                warn_contained(|| {
                    ::tracing::warn!("Failed to create BAL warmer thread pool: {err}");
                });
                None
            }
        }
    })
    .as_ref()
}

/// EIP-7928 `block_access_index` of the pre-block system calls.
/// Only the parallel BAL path reads it, and that path is rayon-gated.
#[cfg(feature = "rayon")]
const PRE_BLOCK_BAL_INDEX: u32 = 0;

/// EIP-8079 `burned_fees` for an LStar block: `base_fee · post_refund_gas +
/// blob_base_fee · blob_gas_used`. `post_refund_gas` is the block's post-refund
/// Σ gas_spent (the running `cumulative_gas_used`, equivalently the last
/// receipt's `cumulative_gas_used`). Callers gate this on `is_lstar` and wrap
/// the result in `Some`. Extracted so the production and verification paths
/// (`execute_block` and both `execute_block_pipeline` arms) derive the burn
/// identically.
fn lstar_burned_fees(
    chain_config: &ethrex_common::types::ChainConfig,
    header: &ethrex_common::types::BlockHeader,
    post_refund_gas: u64,
) -> u64 {
    let evm_cfg = EVMConfig::new_from_chain_config(chain_config, header);
    let blob_base_fee = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_cfg)
        .map(|v| u64::try_from(v).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let blob_gas_used = header.blob_gas_used.unwrap_or(0);
    compute_burned_fees(
        header.base_fee_per_gas.unwrap_or(0),
        // EIP-8079: burn basis is post-refund Σ gas_spent.
        post_refund_gas,
        blob_base_fee,
        blob_gas_used,
    )
}

/// The struct implements the following functions:
/// [LEVM::execute_block]
/// [LEVM::execute_tx]
/// [LEVM::get_state_transitions]
/// [LEVM::process_withdrawals]
#[derive(Debug)]
pub struct LEVM;

/// Build the per-frame receipts (EIP-8141) for a frame transaction from an
/// execution report's `frame_results`. Returns `None` when the report carries
/// no frame results.
fn frame_receipts_from(
    frame_results: Option<Vec<(u8, u64, Vec<Log>)>>,
) -> Option<Vec<FrameReceipt>> {
    frame_results.map(|results| {
        results
            .into_iter()
            .map(|(status, gas_used, logs)| FrameReceipt {
                status,
                gas_used,
                logs,
            })
            .collect()
    })
}

/// Checks that adding `tx_gas_limit` to `block_gas_used` doesn't exceed `block_gas_limit`.
fn check_gas_limit(
    block_gas_used: u64,
    tx_gas_limit: u64,
    block_gas_limit: u64,
) -> Result<(), EvmError> {
    if tx_gas_limit > block_gas_limit.saturating_sub(block_gas_used) {
        return Err(EvmError::Transaction(format!(
            "Gas allowance exceeded: \
             used {block_gas_used} + tx limit {tx_gas_limit} > block limit {block_gas_limit}"
        )));
    }
    Ok(())
}

/// Upper bound on the gas a block can legitimately spend across all its transactions.
///
/// Per transaction `gas_used = regular + state`, so
/// `sum(gas_used) = sum(regular) + sum(state) <= 2 * max(sum(regular), sum(state))`.
/// That max is exactly the block's reported `gas_used`, which a valid block keeps
/// within its gas limit, so no valid block spends more than twice its limit in total.
pub fn block_work_budget(block_gas_limit: u64) -> u64 {
    block_gas_limit.saturating_mul(2)
}

/// Reject a block whose transactions cannot all be admitted, before executing any of
/// them.
///
/// Ordered gas admission ([`check_2d_gas_allowance`]) needs each transaction's real
/// gas, so on the parallel path it can only run once every transaction has executed
/// and its report is held in memory. This bound needs none of that: every transaction
/// spends at least its EIP-7623/7976 floor, so a block whose floors already exceed
/// [`block_work_budget`] cannot pass admission whatever it executes to.
///
/// Sound in the accepting direction: for any block that could be valid,
/// `sum(floor) <= sum(gas_used) <= block_work_budget`, so this never rejects a block
/// ordered admission would have accepted.
pub fn check_minimum_block_work<'a>(
    txs_with_sender: impl IntoIterator<Item = (&'a Transaction, Address)>,
    fork: Fork,
    block_gas_limit: u64,
) -> Result<(), EvmError> {
    let budget = block_work_budget(block_gas_limit);
    let mut floor_total = 0_u64;
    for (tx, sender) in txs_with_sender {
        // The floor is computed from the transaction's own fields, so failing to
        // compute it (an overflow) makes the block invalid rather than a transient
        // error to retry.
        let floor = intrinsic_gas_floor(tx, sender, fork)
            .map_err(|e| EvmError::Transaction(format!("intrinsic gas floor: {e}")))?;
        floor_total = floor_total.saturating_add(floor);
        if floor_total > budget {
            return Err(EvmError::Transaction(format!(
                "Gas allowance exceeded: minimum gas of the block's transactions \
                 {floor_total} exceeds the block work budget {budget} \
                 (block_gas_limit={block_gas_limit})"
            )));
        }
    }
    Ok(())
}

/// Gas spent so far by the transactions parallel execution has finished, per EIP-8037
/// dimension, so it can stop once the block is over its gas limit.
///
/// Ordered admission ([`check_2d_gas_allowance`]) only runs after every transaction
/// has executed, so without this a block that is over its gas limit still costs its
/// full execution, which can be many times the work of any valid block.
///
/// Sound in the accepting direction: a valid block keeps the sum of each dimension
/// within its gas limit, and the transactions finished so far are a subset of the
/// block, so their sums cannot exceed the limit either.
#[derive(Default)]
pub struct CompletedGas {
    regular: AtomicU64,
    state: AtomicU64,
}

impl CompletedGas {
    /// Rejects once the finished transactions exceed the gas limit in either dimension.
    pub fn check(&self, block_gas_limit: u64) -> Result<(), EvmError> {
        let regular = self.regular.load(Ordering::Relaxed);
        let state = self.state.load(Ordering::Relaxed);
        if regular > block_gas_limit || state > block_gas_limit {
            return Err(EvmError::Transaction(format!(
                "Gas allowance exceeded: transactions completed during parallel execution \
                 used regular={regular} state={state}, over block_gas_limit={block_gas_limit}"
            )));
        }
        Ok(())
    }

    /// Adds one finished transaction's gas, then applies [`Self::check`].
    pub fn record(
        &self,
        regular_gas: u64,
        state_gas: u64,
        block_gas_limit: u64,
    ) -> Result<(), EvmError> {
        self.regular.fetch_add(regular_gas, Ordering::Relaxed);
        self.state.fetch_add(state_gas, Ordering::Relaxed);
        self.check(block_gas_limit)
    }
}

/// The deferred BAL validation error of the lowest-index transaction that failed it,
/// shared by every transaction of a parallel block execution.
///
/// One error is held however many transactions fail, and a transaction is not validated
/// once one before it has failed: the block is rejected with that error whatever the
/// later ones would do. Every transaction still executes, so the gas-limit stop keeps
/// priority over any BAL error, as it does when nothing fails, and every transaction
/// before the held one is validated, so the error reported is the earliest failing
/// transaction's and does not depend on scheduling.
#[derive(Default)]
pub struct EarliestBalError(Mutex<Option<(usize, EvmError)>>);

impl EarliestBalError {
    fn held(&self) -> MutexGuard<'_, Option<(usize, EvmError)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a transaction before `tx_idx` has already failed validation.
    pub fn precedes(&self, tx_idx: usize) -> bool {
        self.held()
            .as_ref()
            .is_some_and(|(failed, _)| *failed < tx_idx)
    }

    /// Holds `err` as transaction `tx_idx`'s unless an earlier transaction's is held.
    pub fn record(&self, tx_idx: usize, err: EvmError) {
        let mut held = self.held();
        if held.as_ref().is_none_or(|(failed, _)| tx_idx < *failed) {
            *held = Some((tx_idx, err));
        }
    }

    /// The held error, if any.
    pub fn take(&self) -> Option<EvmError> {
        self.held().take().map(|(_, err)| err)
    }
}

/// EIP-8037 (Amsterdam+, execution-specs PR #2703) per-tx 2D inclusion check.
///
/// A tx is rejected (block invalid) if its worst-case contribution to either
/// dimension exceeds the remaining budget at tx inclusion time:
///
/// - regular dim: `min(TX_MAX_GAS_LIMIT, tx.gas) > block_gas_limit - block_regular_gas_used`
/// - state dim:   `tx.gas > block_gas_limit - block_state_gas_used`
///
/// The full `tx.gas` is used in both dimensions (only the regular dimension is
/// capped at `TX_MAX_GAS_LIMIT`); intrinsic underfunding is rejected separately
/// in transaction validation, not here. Mirrors
/// `src/ethereum/forks/amsterdam/fork.py` `check_transaction` at the
/// `tests-glamsterdam-devnet@v7.1.0` spec.
///
/// Note: `block_gas_used_regular` here equals EELS's `block_output.block_gas_used`
/// because our `report.gas_used` already reflects `max(raw_regular, calldata_floor)`
/// per-tx — i.e. the floor is applied before aggregation, not after. Keep this in
/// sync with the aggregation loop in [`execute_block_parallel`].
pub fn check_2d_gas_allowance(
    tx: &Transaction,
    block_gas_used_regular: u64,
    block_gas_used_state: u64,
    block_gas_limit: u64,
) -> Result<(), EvmError> {
    let tx_gas = tx.gas_limit();
    let regular_available = block_gas_limit.saturating_sub(block_gas_used_regular);
    let state_available = block_gas_limit.saturating_sub(block_gas_used_state);

    // Regular dim: worst-case regular contribution = full tx.gas, capped at
    // TX_MAX_GAS_LIMIT. The spec uses the full tx gas with no intrinsic
    // subtraction; intrinsic underfunding is rejected separately in transaction
    // validation, not by this inclusion check.
    let regular_contrib = tx_gas.min(TX_MAX_GAS_LIMIT_AMSTERDAM);
    if regular_contrib > regular_available {
        return Err(EvmError::Transaction(format!(
            "Gas allowance exceeded: regular dim worst-case {regular_contrib} > \
             available {regular_available} (block_gas_used_regular={block_gas_used_regular}, \
             block_gas_limit={block_gas_limit})"
        )));
    }

    // State dim: worst-case state contribution = full tx.gas.
    let state_contrib = tx_gas;
    if state_contrib > state_available {
        return Err(EvmError::Transaction(format!(
            "Gas allowance exceeded: state dim worst-case {state_contrib} > \
             available {state_available} (block_gas_used_state={block_gas_used_state}, \
             block_gas_limit={block_gas_limit})"
        )));
    }

    Ok(())
}

/// Error type for BAL validation failures, distinguishing state mismatches
/// from database errors.
///
/// Public so [`LEVM::validate_tx_execution`] is directly callable (and its
/// error variants inspectable) from unit tests outside this crate.
#[cfg(feature = "rayon")]
#[derive(Debug, thiserror::Error)]
pub enum BalValidationError {
    #[error("{0}")]
    Mismatch(String),
    #[error("{0}")]
    Database(String),
}

/// Runs `check` on every entry of `map` and returns the failure of the lowest key.
///
/// A seeded map walks in a different order on every node and every run, so stopping at the
/// first failure the walk meets would name a different offender for the same invalid block.
/// A map that passes is walked once, in its own order; only a failure pays for sorting the
/// keys and walking again. `check` only reads, so the second walk sees what the first did.
#[cfg(feature = "rayon")]
fn first_failure_by_key<K: Ord, V, S, E>(
    map: &std::collections::HashMap<K, V, S>,
    mut check: impl FnMut(&K, &V) -> Result<(), E>,
) -> Result<(), E> {
    if map
        .iter()
        .try_for_each(|(key, value)| check(key, value))
        .is_ok()
    {
        return Ok(());
    }
    let mut entries: Vec<(&K, &V)> = map.iter().collect();
    entries.sort_unstable_by_key(|(a, _)| *a);
    entries
        .into_iter()
        .try_for_each(|(key, value)| check(key, value))
}

/// Transactions a warming worker runs in order on one database.
#[cfg(feature = "rayon")]
struct WarmUnit<'a> {
    sender: Address,
    txs: Vec<&'a Transaction>,
    /// Optional precomputed verified canonical hashes under `NativeCrypto` (1:1 with `txs`),
    /// populated by mempool prewarming from `MempoolTransaction::tx_hash()` so capture never
    /// re-encodes or re-hashes unseeded transactions.
    tx_hashes: Vec<H256>,
    /// Block positions of `txs`.
    positions: Vec<usize>,
    /// A single transaction taken out of its sender's group, run against the parent state.
    split: bool,
    /// True when an earlier transaction from `sender` was dispatched in the warm-store head slice,
    /// so this tail unit captures results only once the head transaction's nonce is committed on
    /// the overlay (and otherwise warms caches/precompiles unchecked while Wave 2 watches it).
    prior_head_sender: bool,
}

#[cfg(feature = "rayon")]
impl WarmUnit<'_> {
    fn gas_limit(&self) -> u64 {
        self.txs.iter().map(|tx| tx.gas_limit()).sum()
    }

    /// Block position of the unit's first transaction, which execution reaches first.
    fn first_position(&self) -> usize {
        self.positions.first().copied().unwrap_or(usize::MAX)
    }

    fn last_position(&self) -> usize {
        self.positions.last().copied().unwrap_or(usize::MAX)
    }
}

/// One unit per sender, so nonce/balance changes propagate within a group.
#[cfg(feature = "rayon")]
fn group_by_sender<'a>(txs_with_sender: &[(&'a Transaction, Address)]) -> Vec<WarmUnit<'a>> {
    group_by_sender_offset(txs_with_sender, 0)
}

/// Like [`group_by_sender`], assigning block positions starting at `base_position`.
#[cfg(feature = "rayon")]
fn group_by_sender_offset<'a>(
    txs_with_sender: &[(&'a Transaction, Address)],
    base_position: usize,
) -> Vec<WarmUnit<'a>> {
    // Seeded: the keys are the senders of mempool and block transactions, addresses their owners
    // choose.
    let mut sender_groups: SeededHashMap<Address, (Vec<&Transaction>, Vec<usize>)> =
        SeededHashMap::default();
    for (idx, (tx, sender)) in txs_with_sender.iter().enumerate() {
        let (txs, positions) = sender_groups.entry(*sender).or_default();
        txs.push(*tx);
        positions.push(base_position + idx);
    }
    let mut units: Vec<WarmUnit<'a>> = sender_groups
        .into_iter()
        .map(|(sender, (txs, positions))| WarmUnit {
            sender,
            txs,
            tx_hashes: Vec::new(),
            positions,
            split: false,
            prior_head_sender: false,
        })
        .collect();
    // A seeded map lists its senders in a different order every time; the units go out in the
    // order of their first transaction, as the callers that split them already sort them.
    units.sort_by_key(WarmUnit::first_position);
    units
}

#[cfg(feature = "rayon")]
fn group_mempool_by_sender<'a>(
    txs_with_sender: &'a [(ethrex_common::types::MempoolTransaction, Address)],
) -> Vec<WarmUnit<'a>> {
    type MempoolSenderGroup<'b> = (Vec<&'b Transaction>, Vec<H256>, Vec<usize>);
    let mut sender_groups: SeededHashMap<Address, MempoolSenderGroup<'a>> =
        SeededHashMap::default();
    for (idx, (mtx, sender)) in txs_with_sender.iter().enumerate() {
        let (txs, hashes, positions) = sender_groups.entry(*sender).or_default();
        txs.push(mtx.transaction());
        hashes.push(mtx.tx_hash());
        positions.push(idx);
    }
    let mut units: Vec<WarmUnit<'a>> = sender_groups
        .into_iter()
        .map(|(sender, (txs, tx_hashes, positions))| WarmUnit {
            sender,
            txs,
            tx_hashes,
            positions,
            split: false,
            prior_head_sender: false,
        })
        .collect();
    units.sort_by_key(WarmUnit::first_position);
    units
}

/// Per-block cap on background EIP-7702 authorization pre-recoveries so a single block cannot
/// self-evict the 4,096-entry process-level authority cache or stall cancellation.
#[cfg(feature = "rayon")]
const MAX_EIP7702_PREWARM_AUTHS: usize = 256;

/// Minimum authorization-list length on a single Type-4 transaction before warm-store execution
/// spawns a spare-worker background EIP-7702 recovery helper alongside Wave 1. Smaller lists are
/// already warmed directly by Wave 1 without extra task scheduling.
#[cfg(feature = "rayon")]
const EIP7702_BACKGROUND_WARM_MIN_LIST_LEN: usize = 8;

/// Maximum total authorization tuples scanned per call to [`warm_eip7702_authorizations`] so a
/// huge list of wrong-chain or already-cached tuples cannot spin on a cancelled block.
#[cfg(feature = "rayon")]
const MAX_EIP7702_PREWARM_SCAN: usize = 4_096;

/// Optional background EIP-7702 authorization warming context passed into `warm_units_discovering`
/// so a single idle Wave-1 lane can warm large Type-4 authorization lists while another Wave-1
/// lane is still active and all prelaunch tasks have completed.
#[cfg(feature = "rayon")]
struct Eip7702WarmHelper<'a> {
    txs: &'a [Transaction],
    chain_id: u64,
    fork: Fork,
    budget: &'a AtomicUsize,
    /// Optional count of in-flight head/monster prelaunch tasks on the same Rayon pool; the idle
    /// helper runs only once this reaches `0`.
    prelaunch_remaining: Option<&'a AtomicUsize>,
}

/// Drop guard that sets an `AtomicBool` flag to `true` on scope exit (including early returns and
/// unwinds), used to cancel background helper tasks if Wave 1 returns early or unwinds.
#[cfg(feature = "rayon")]
struct SetBoolOnDrop<'a>(&'a AtomicBool);

#[cfg(feature = "rayon")]
impl Drop for SetBoolOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Maximum transactions scanned per call to [`warm_eip7702_authorizations`] so a block full of
/// non-Type-4 or short-list transactions stays strictly bounded.
#[cfg(feature = "rayon")]
const MAX_EIP7702_PREWARM_TX_SCAN: usize = 4_096;

/// Atomically decrements `budget` by 1 if non-zero, returning `true` iff a slot was claimed.
#[cfg(feature = "rayon")]
#[inline]
fn try_claim_budget(budget: &AtomicUsize) -> bool {
    let mut cur = budget.load(Ordering::Acquire);
    while let Some(next) = cur.checked_sub(1) {
        match budget.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => cur = observed,
        }
    }
    false
}

/// Maximum per-block Wave-2 dirty trie write extractions so a conflict-heavy block cannot
/// loop scanning `GeneralizedDatabase` repeatedly outside the execution budget.
#[cfg(feature = "rayon")]
const WAVE2_MAX_TRIE_EXTRACTIONS: usize = 16;

/// Warms the process-level EIP-7702 authority recovery cache on a single spare worker for distinct
/// eligible uncached authorization tuples in `txs` (post-Prague, matching `chain_id` or chain_id
/// 0, `nonce < MAX`, bounded by a single shared per-block `budget`, deduplicated across tuples,
/// and checking `should_stop` before every recovery). Runs sequentially on the calling worker so
/// it never steals Rayon pool cores from Wave 1. Compiled out on `zkvm` where the host cache is
/// disabled, and zero-overhead when no eligible Type-4 tuples are present or all are cached.
#[cfg(feature = "rayon")]
fn warm_eip7702_authorizations(
    txs: &[Transaction],
    chain_id: u64,
    fork: Fork,
    crypto: &dyn Crypto,
    budget: &AtomicUsize,
    min_list_len: usize,
    should_stop: &(dyn Fn() -> bool + Sync),
) {
    #[cfg(target_os = "zkvm")]
    {
        let _ = (
            txs,
            chain_id,
            fork,
            crypto,
            budget,
            min_list_len,
            should_stop,
        );
    }
    #[cfg(not(target_os = "zkvm"))]
    {
        if fork < Fork::Prague
            || !crypto.uses_global_recovery_cache()
            || should_stop()
            || budget.load(Ordering::Relaxed) == 0
        {
            return;
        }
        let chain_id_u256 = U256::from(chain_id);
        let mut seen: SeededHashSet<(U256, Address, u64, U256, U256, U256)> =
            SeededHashSet::default();
        let mut scanned = 0usize;
        for (tx_idx, tx) in txs.iter().enumerate() {
            if tx_idx >= MAX_EIP7702_PREWARM_TX_SCAN || should_stop() {
                return;
            }
            if let Some(auth_list) = tx.authorization_list()
                && auth_list.len() >= min_list_len
            {
                for auth in auth_list {
                    if scanned >= MAX_EIP7702_PREWARM_SCAN || should_stop() {
                        return;
                    }
                    scanned += 1;
                    if (!auth.chain_id.is_zero() && auth.chain_id != chain_id_u256)
                        || auth.nonce == u64::MAX
                    {
                        continue;
                    }
                    let dedup_key = (
                        auth.chain_id,
                        auth.address,
                        auth.nonce,
                        auth.y_parity,
                        auth.r_signature,
                        auth.s_signature,
                    );
                    if !seen.insert(dedup_key) {
                        continue;
                    }
                    if ethrex_levm::utils::eip7702_cached_authority(auth).is_some() {
                        continue;
                    }
                    // Claim one slot from the shared per-block distinct-tuple budget.
                    if !try_claim_budget(budget) {
                        return;
                    }
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let _ = ethrex_levm::utils::eip7702_recover_address_speculative(
                                auth, crypto,
                            );
                        }))
                    {
                        dispose_panic_payload(payload);
                    }
                }
            }
        }
    }
}

/// Recovers transaction senders in parallel; skips Rayon dispatch entirely when senders are
/// already cached (e.g. from `GLOBAL_SIGNER_CACHE` when `crypto` opts in), and only fans out
/// uncached indices across Rayon workers so mixed mempool/private blocks load-balance evenly.
/// Stops scheduling work on cancellation (`Ok(None)`) or for indices above the lowest failing
/// index while allowing lower indices to finish so error reporting remains deterministic.
#[cfg(all(test, feature = "rayon"))]
fn recover_tx_slice_senders<'a>(
    txs: &'a [Transaction],
    crypto: &dyn Crypto,
    fine_grained: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<(&'a Transaction, Address)>>, EvmError> {
    recover_tx_slice_senders_with_cache(txs, 0..txs.len(), None, crypto, fine_grained, should_stop)
}

#[cfg(feature = "rayon")]
fn recover_tx_slice_senders_with_cache<'a>(
    full_txs: &'a [Transaction],
    range: std::ops::Range<usize>,
    tx_cache: Option<&BlockTxCache>,
    crypto: &dyn Crypto,
    fine_grained: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<(&'a Transaction, Address)>>, EvmError> {
    use rayon::prelude::*;
    if should_stop() {
        return Ok(None);
    }
    let base_pos = range.start;
    let txs = &full_txs[range];
    let use_local_cache = Transaction::crypto_allows_tx_cache(crypto);
    let ignore_public_cache = tx_cache.is_some();
    let bound_cache = tx_cache.filter(|c| c.matches_bound_slice(full_txs));
    let mut out: Vec<(&'a Transaction, Address)> = Vec::with_capacity(txs.len());
    let mut missing: Vec<usize> = Vec::new();
    for (idx, tx) in txs.iter().enumerate() {
        if idx & 63 == 0 && should_stop() {
            return Ok(None);
        }
        let slot_pos = base_pos + idx;
        let cached = if use_local_cache {
            if let Some(c) = bound_cache {
                c.cached_sender_at(full_txs, slot_pos)
                    .or_else(|| {
                        c.bound_decoded(full_txs)
                            .and_then(|d| d.sealed_sender_hint_at(slot_pos, crypto))
                    })
                    .or_else(|| tx.sealed_sender_cache())
            } else if ignore_public_cache {
                tx.sealed_sender_cache()
            } else {
                tx.cached_sender()
            }
        } else {
            match tx {
                Transaction::FrameTransaction(frame_tx) => Some(frame_tx.sender),
                Transaction::PrivilegedL2Transaction(priv_tx) => Some(priv_tx.from),
                _ => None,
            }
        };
        if let Some(sender) = cached {
            if use_local_cache && let Some(c) = bound_cache {
                c.set_cached_sender_at(full_txs, slot_pos, sender);
            }
            out.push((tx, sender));
        } else {
            out.push((tx, Address::zero()));
            missing.push(idx);
        }
    }
    if should_stop() {
        return Ok(None);
    }
    let recover_one = |idx: usize, tx: &'a Transaction| -> Result<Address, EvmError> {
        let slot_pos = base_pos + idx;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(c) = bound_cache {
                c.tx_sender_at(full_txs, slot_pos, crypto)
            } else if ignore_public_cache {
                tx.recover_sender_no_public_cache(crypto).map(|(s, _)| s)
            } else {
                tx.sender(crypto)
            }
        })) {
            Ok(Ok(sender)) => Ok(sender),
            Ok(Err(error)) => Err(EvmError::Transaction(format!(
                "Couldn't recover addresses with error: {error}"
            ))),
            Err(payload) => {
                dispose_panic_payload(payload);
                Err(EvmError::Transaction(
                    "Couldn't recover addresses: crypto panicked".to_string(),
                ))
            }
        }
    };
    if missing.len() <= 2 {
        for idx in missing {
            if should_stop() {
                return Ok(None);
            }
            let res = recover_one(idx, &txs[idx]);
            if should_stop() {
                return Ok(None);
            }
            out[idx].1 = res?;
        }
    } else {
        // Process uncached indices in strictly ascending bounded chunks so cancellation stops
        // promptly between chunks without scanning the remaining slice, and any error in an
        // earlier chunk deterministically short-circuits all higher-index chunks.
        const SENDER_RECOVER_CHUNK: usize = 128;
        let mut first_err: Option<(usize, EvmError)> = None;
        for chunk in missing.chunks(SENDER_RECOVER_CHUNK) {
            if should_stop() {
                return Ok(None);
            }
            let earliest_err_idx = AtomicUsize::new(usize::MAX);
            let cancelled_any = AtomicBool::new(false);
            let worker_fn = |&idx: &usize| -> Option<(usize, Result<Address, EvmError>)> {
                if should_stop() {
                    cancelled_any.store(true, Ordering::Relaxed);
                    return None;
                }
                if idx >= earliest_err_idx.load(Ordering::Relaxed) {
                    return None;
                }
                let res = recover_one(idx, &txs[idx]);
                if res.is_err() {
                    earliest_err_idx.fetch_min(idx, Ordering::Relaxed);
                }
                Some((idx, res))
            };
            let recovered: Vec<(usize, Result<Address, EvmError>)> =
                if fine_grained || chunk.len() < 64 {
                    chunk
                        .par_iter()
                        .with_min_len(1)
                        .filter_map(worker_fn)
                        .collect()
                } else {
                    chunk.par_iter().filter_map(worker_fn).collect()
                };
            if cancelled_any.load(Ordering::Relaxed) || should_stop() {
                return Ok(None);
            }
            for (idx, res) in recovered {
                match res {
                    Ok(sender) => out[idx].1 = sender,
                    Err(err) => {
                        if first_err
                            .as_ref()
                            .is_none_or(|(prev_idx, _)| idx < *prev_idx)
                        {
                            first_err = Some((idx, err));
                        }
                    }
                }
            }
            if let Some((_, err)) = first_err {
                return Err(err);
            }
        }
    }
    Ok(Some(out))
}

/// Share of a block's transaction gas limit above which a sender's group is split for warming.
#[cfg(feature = "rayon")]
const HEAVY_SENDER_GAS_FRACTION: u64 = 8;

/// Splits each heavy sender group into one unit per transaction, then orders the units by
/// the block position of their first transaction, the order execution reaches them. A group
/// is heavy when its transactions' gas limits add up to more than an eighth of the block's,
/// and to more than a worker's fair share.
///
/// A group is warmed sequentially, so one sender with several large transactions makes the
/// warmer as slow as execution itself, and execution pays every cold read. Gas limits
/// understate such a sender, since other transactions declare far more gas than they use,
/// hence the low threshold. Warming those transactions in parallel against the parent state reads what their execution reads as
/// long as they do not depend on each other's writes; if one does, its warming just reads
/// less. Lighter groups stay whole, so their transactions still see their predecessors'
/// writes, and blocks without a heavy sender warm exactly as before.
#[cfg(feature = "rayon")]
fn split_heavy_sender_groups(groups: Vec<WarmUnit<'_>>, workers: usize) -> Vec<WarmUnit<'_>> {
    let total_gas: u64 = groups.iter().map(WarmUnit::gas_limit).sum();
    let threshold = (total_gas / workers.max(1) as u64).max(total_gas / HEAVY_SENDER_GAS_FRACTION);
    let mut units = Vec::with_capacity(groups.len());
    for group in groups {
        if group.txs.len() > 1 && group.gas_limit() > threshold {
            units.extend(
                group
                    .txs
                    .into_iter()
                    .zip(group.positions)
                    .map(|(tx, position)| WarmUnit {
                        sender: group.sender,
                        txs: vec![tx],
                        tx_hashes: Vec::new(),
                        positions: vec![position],
                        split: true,
                        prior_head_sender: group.prior_head_sender,
                    }),
            );
        } else {
            units.push(group);
        }
    }
    units.sort_by_key(WarmUnit::first_position);
    units
}

/// Minimum single-transaction gas limit inside a multi-tx sender group on a warm store above
/// which the group is split so later transactions still warm caches and precompiles in parallel
/// instead of stalling behind a single multi-million-gas leader.
#[cfg(feature = "rayon")]
const WARM_SPLIT_MONSTER_TX_GAS: u64 = 8_000_000;

/// On a warm store, keeps ordinary heavy sender groups whole so every transaction in the sender's
/// nonce chain stays capture-eligible for speculative reuse, splitting only extreme multi-tx
/// groups that exceed half the block's gas limit or contain a `>= 8M` gas transaction (where
/// sequential warming on one core would stall behind the leader and miss parallel cache/precompile
/// warming for the remaining transactions).
#[cfg(feature = "rayon")]
fn split_warm_monster_sender_groups(
    groups: Vec<WarmUnit<'_>>,
    block_gas_limit: u64,
) -> Vec<WarmUnit<'_>> {
    let half_block_gas = block_gas_limit / 2;
    let mut units = Vec::with_capacity(groups.len());
    for group in groups {
        let has_monster_tx = group
            .txs
            .iter()
            .any(|tx| tx.gas_limit() >= WARM_SPLIT_MONSTER_TX_GAS);
        if group.txs.len() > 1 && (group.gas_limit() > half_block_gas || has_monster_tx) {
            units.extend(
                group
                    .txs
                    .into_iter()
                    .zip(group.positions)
                    .map(|(tx, position)| WarmUnit {
                        sender: group.sender,
                        txs: vec![tx],
                        tx_hashes: Vec::new(),
                        positions: vec![position],
                        split: true,
                        prior_head_sender: group.prior_head_sender,
                    }),
            );
        } else {
            units.push(group);
        }
    }
    units.sort_by_key(WarmUnit::first_position);
    units
}

/// Pre-compiled per-account read predicate built in parallel by the warmer so `holds()` and
/// `is_stale()` scan a flat contiguous slice with zero secondary hash-table lookups.
struct AccountReadCheck {
    address: Address,
    before: AccountSnapshot,
    is_sender: bool,
    exact_balance: bool,
    min_balance: Option<U256>,
    max_balance_increase: Option<U256>,
    exact_nonce: bool,
}

/// Pre-compiled per-account write entry carrying the before balance/nonce so `apply()` needs
/// zero map lookups into read sets.
struct AccountWrite {
    address: Address,
    before_balance: U256,
    before_nonce: u64,
    after: AccountSnapshot,
}

/// Pre-compiled per-slot write entry carrying the pre-tx value so `apply()` can maintain
/// `initial_accounts_state` baselines without `holds()` polluting the DB on read-only slots.
#[derive(Clone, Copy)]
struct SlotWrite {
    address: Address,
    key: H256,
    before: U256,
    after: U256,
}

/// Storage reads grouped by account address so `holds()` probes `db.current_accounts_state`
/// once per contract instead of once per slot.
type AccountSlotReads = Vec<(Address, Vec<(H256, U256)>)>;

/// Pre-compiled read sets produced by [`WarmedTx::compile_reads`].
#[cfg(any(feature = "rayon", test))]
struct CompiledReads {
    sender_nonce: Option<u64>,
    account_reads: Vec<AccountReadCheck>,
    slot_reads: AccountSlotReads,
}

/// Expected invariants when a transaction directly touched `coinbase` (e.g. MEV builder tip),
/// allowing replay even as `coinbase`'s balance grows across earlier transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoinbaseTouchCheck {
    has_storage: bool,
    nonce_is_zero: bool,
    /// Largest balance increase observed on `coinbase` during the transaction (including
    /// intermediate value transfers that may later revert), so overflow is checked even
    /// when net `coinbase_credit` is smaller.
    max_balance_increase: U256,
}

/// Batched non-blocking overlay publish buffer threaded through [`WarmedTx::apply`].
#[cfg(feature = "rayon")]
struct OverlayPublishBuf<'a> {
    overlay: &'a CommittedOverlay,
    pending_accounts: &'a mut Vec<(Address, OverlayAccount)>,
    pending_slots: &'a mut Vec<((Address, H256), U256)>,
    pending_codes: &'a mut Vec<Code>,
    acct_only_count: &'a mut usize,
    deferred_count: &'a mut usize,
    /// Seeded: code hashes are chosen by whoever deploys the code, and calling deployed code
    /// again is cheap.
    published_codes: &'a mut SeededHashSet<H256>,
}

/// Maximum number of consecutive contended overlay publishes Core 0 will defer before
/// falling back to a blocking write so Wave-2 never goes blind under a sustained reader storm.
#[cfg(feature = "rayon")]
const OVERLAY_MAX_DEFERRED_PUBLISHES: usize = 8;

/// Maximum buffered deferred slots before Core 0 forces a blocking overlay publish.
#[cfg(feature = "rayon")]
const OVERLAY_MAX_DEFERRED_SLOTS: usize = 128;

/// Maximum time canonical execution will wait for a single already-in-flight warmer worker on a
/// multi-million-gas transaction before falling back to executing it directly.
const IN_FLIGHT_WAIT_MAX_BUDGET: std::time::Duration = std::time::Duration::from_millis(1);

/// Cumulative cap across a single block on time Core 0 may spend waiting for in-flight warmer
/// workers so multiple conflicting or slow speculative runs cannot stack stalls on warm blocks.
const BLOCK_IN_FLIGHT_WAIT_BUDGET: std::time::Duration = std::time::Duration::from_millis(1);

/// Minimum transaction gas limit worth parking Core 0 on a condvar for an in-flight warmer run;
/// cheaper transactions execute faster directly than waiting on a cross-thread wake.
const IN_FLIGHT_WAIT_MIN_GAS: u64 = 1_500_000;

/// Minimum worker head-start before Core 0 parks waiting; if a worker just started executing this
/// slot, running directly on Core 0 avoids conflict risk and wastes less time.
const IN_FLIGHT_MIN_ELAPSED: std::time::Duration = std::time::Duration::from_micros(300);

/// Block header environment under which a pre-slot mempool transaction was speculatively warmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrewarmHeaderEnv {
    pub number: u64,
    pub timestamp: u64,
    pub gas_limit: u64,
    pub base_fee_per_gas: Option<u64>,
    pub excess_blob_gas: Option<u64>,
    /// Effective EIP-4844/7892 blob base fee computed under the active blob schedule.
    pub base_blob_fee_per_gas: U256,
    pub coinbase: Address,
    pub prev_randao: H256,
}

impl PrewarmHeaderEnv {
    pub fn from_header(header: &BlockHeader, base_blob_fee_per_gas: U256) -> Self {
        Self {
            number: header.number,
            timestamp: header.timestamp,
            gas_limit: header.gas_limit,
            base_fee_per_gas: header.base_fee_per_gas,
            excess_blob_gas: header.excess_blob_gas,
            base_blob_fee_per_gas,
            coinbase: header.coinbase,
            prev_randao: header.prev_randao,
        }
    }
}

/// Immutable dirty trie-key summary attached to each entry in [`PrewarmedTxMap`]. Shared via
/// `Arc` so both idle-slot coverage checks (`mark_trie_warmed_if_covered`) and warmer-thread
/// seeded fallback collection (`collect_seeded_unwarmed_trie_keys`) inspect dirty keys completely
/// lock-free without ever holding `PrewarmedTxMap::inner` during scans or `entry.slot` while
/// Core 0 runs `try_lock`.
#[cfg(feature = "rayon")]
#[derive(Clone)]
struct IdleCoverageSnapshot {
    /// Quiescent (even) `Store::trie_commit_generation` at which these coverage bits were
    /// recorded. Readers only consult this snapshot when the live commit generation matches.
    commit_gen: u64,
    /// Per-account idle-coverage bitmap (`1 << (i & 63)` in `accounts[i >> 6]`).
    accounts: Box<[u64]>,
    /// Per-slot idle-coverage bitmap (`1 << (i & 63)` in `slots[i >> 6]`).
    slots: Box<[u64]>,
    /// Exact count of `1` bits currently set in `accounts` (enables O(1) full-coverage checks).
    warmed_accounts: usize,
    /// Exact count of `1` bits currently set in `slots` (enables O(1) full-coverage checks).
    warmed_slots: usize,
    all_warmed: bool,
}

#[cfg(feature = "rayon")]
impl IdleCoverageSnapshot {
    #[inline]
    fn account_warmed_at(&self, idx: usize) -> bool {
        self.all_warmed
            || self
                .accounts
                .get(idx >> 6)
                .is_some_and(|&w| (w & (1u64 << (idx & 63))) != 0)
    }

    #[inline]
    fn slot_warmed_at(&self, idx: usize) -> bool {
        self.all_warmed
            || self
                .slots
                .get(idx >> 6)
                .is_some_and(|&w| (w & (1u64 << (idx & 63))) != 0)
    }
}

/// Outcome of updating one [`PrewarmDirtyKeys`] handle's idle trie coverage at a commit generation.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleCoverageMarkOutcome {
    /// Handle is fully covered at `commit_gen` (either previously or as of this update).
    FullyCovered,
    /// Handle still has uncovered keys at `commit_gen`.
    Partial,
    /// Handle already carries coverage from a newer commit generation (`> commit_gen`).
    Superseded,
    /// Interrupted by `should_stop()`.
    Stopped,
}

#[cfg(feature = "rayon")]
pub struct PrewarmDirtyKeys {
    accounts: Box<[Address]>,
    /// Sorted by `(address, key)` (copied from `WarmedTx::slots`), enabling O(log N) contract skip
    /// via `partition_point` once the slot budget fills.
    slots: Box<[(Address, H256)]>,
    coinbase_credit: U256,
    /// Atomically published generation-tagged idle coverage snapshot. Replacing the entire
    /// `Arc<IdleCoverageSnapshot>` on a newer commit generation prevents readers from ever
    /// mixing bits across generations while allowing newer generations to publish fresh coverage
    /// after an earlier generation only achieved partial coverage.
    idle_coverage: std::sync::Mutex<Option<Arc<IdleCoverageSnapshot>>>,
}

#[cfg(feature = "rayon")]
impl PrewarmDirtyKeys {
    fn count_unique_slot_owners(slots: &[SlotWrite]) -> usize {
        let mut count = 0usize;
        let mut prev: Option<Address> = None;
        for s in slots {
            if prev != Some(s.address) {
                prev = Some(s.address);
                count += 1;
            }
        }
        count
    }

    fn estimate_bytes_for(warmed: &WarmedTx) -> usize {
        // Upper bound on deduplicated account + slot-owner union length (never underestimates,
        // including the lazily allocated `IdleCoverageSnapshot` bitmaps).
        let max_accounts = warmed
            .accounts
            .len()
            .saturating_add(Self::count_unique_slot_owners(&warmed.slots));
        let acct_words = max_accounts.div_ceil(64);
        let slot_words = warmed.slots.len().div_ceil(64);
        std::mem::size_of::<Self>()
            + std::mem::size_of::<IdleCoverageSnapshot>()
            + 32
            + max_accounts.saturating_mul(std::mem::size_of::<Address>())
            + warmed
                .slots
                .len()
                .saturating_mul(std::mem::size_of::<(Address, H256)>())
            + acct_words
                .saturating_add(slot_words)
                .saturating_mul(std::mem::size_of::<u64>())
    }

    fn from_warmed(warmed: &WarmedTx) -> Self {
        // Include both changed accounts and every dirty slot's owner address in `accounts`
        // (sorted and deduplicated) so `IdleCoverageSnapshot::accounts` tracks owner coverage
        // independently and an uncovered slot never re-adds an already-covered owner to the
        // in-block account budget.
        let mut acct_vec: Vec<Address> = Vec::with_capacity(
            warmed
                .accounts
                .len()
                .saturating_add(Self::count_unique_slot_owners(&warmed.slots)),
        );
        acct_vec.extend(warmed.accounts.iter().map(|a| a.address));
        let mut prev_owner: Option<Address> = None;
        for s in &warmed.slots {
            if prev_owner != Some(s.address) {
                prev_owner = Some(s.address);
                acct_vec.push(s.address);
            }
        }
        acct_vec.sort_unstable();
        acct_vec.dedup();
        let accounts: Box<[Address]> = acct_vec.into_boxed_slice();
        let slots: Box<[(Address, H256)]> =
            warmed.slots.iter().map(|s| (s.address, s.key)).collect();
        Self {
            accounts,
            slots,
            coinbase_credit: warmed.coinbase_credit,
            idle_coverage: std::sync::Mutex::new(None),
        }
    }

    #[doc(hidden)]
    pub fn from_raw_keys(
        mut slots: Vec<(Address, H256)>,
        mut accounts: Vec<Address>,
        coinbase_credit: U256,
    ) -> Self {
        slots.sort_unstable();
        slots.dedup();
        accounts.extend(slots.iter().map(|(addr, _)| *addr));
        accounts.sort_unstable();
        accounts.dedup();
        Self {
            accounts: accounts.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            coinbase_credit,
            idle_coverage: std::sync::Mutex::new(None),
        }
    }

    pub fn is_trie_warmed(&self) -> bool {
        self.idle_coverage
            .lock()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|c| c.all_warmed))
    }

    /// Clones the `Arc<IdleCoverageSnapshot>` iff it was recorded at the currently quiescent
    /// `current_commit_gen` (even and unchanged since idle warming).
    fn coverage_snapshot_for(&self, current_commit_gen: u64) -> Option<Arc<IdleCoverageSnapshot>> {
        if !current_commit_gen.is_multiple_of(2) {
            return None;
        }
        self.idle_coverage
            .lock()
            .ok()?
            .as_ref()
            .filter(|cov| cov.commit_gen == current_commit_gen)
            .map(Arc::clone)
    }

    /// Source-compatible wrapper for [`Self::mark_weak_if_covered_at_and_retain`] stamping
    /// coverage at commit generation `0`.
    pub fn mark_weak_if_covered_and_retain(
        handles: &mut Vec<std::sync::Weak<Self>>,
        walked_slots: &SeededHashSet<(Address, H256)>,
        walked_accounts: &SeededHashSet<Address>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        Self::mark_weak_if_covered_at_and_retain(
            handles,
            walked_slots,
            walked_accounts,
            0,
            should_stop,
        );
    }

    /// Records per-key and full idle coverage for each live handle in `handles` at quiescent
    /// `commit_gen` (`commit_gen.is_multiple_of(2)`), pruning expired (`Weak`) and fully covered
    /// handles in place. When `commit_gen` advances past an earlier partial stamp, publishes a
    /// fresh bitmap paired atomically with `commit_gen` so readers never mix bits from different
    /// generations. Never acquires `PrewarmedTxMap::inner` and polls `should_stop` outside any
    /// per-handle lock so `newPayload` seeding can never be blocked.
    pub fn mark_weak_if_covered_at_and_retain(
        handles: &mut Vec<std::sync::Weak<Self>>,
        walked_slots: &SeededHashSet<(Address, H256)>,
        walked_accounts: &SeededHashSet<Address>,
        commit_gen: u64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        Self::mark_weak_if_covered_collecting(
            handles,
            None,
            walked_slots,
            walked_accounts,
            commit_gen,
            should_stop,
        );
    }

    pub fn accounts(&self) -> &[Address] {
        &self.accounts
    }

    pub fn slots(&self) -> &[(Address, H256)] {
        &self.slots
    }

    /// Updates this handle's per-key and full idle trie coverage at quiescent `commit_gen`
    /// (`commit_gen.is_multiple_of(2)`), allocating bitmaps ONLY when at least one new bit flips
    /// `0 -> 1` on a partial handle and skipping snapshot mutation completely when no bit changes.
    pub fn mark_idle_coverage_at(
        &self,
        walked_slots: &SeededHashSet<(Address, H256)>,
        walked_accounts: &SeededHashSet<Address>,
        commit_gen: u64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> IdleCoverageMarkOutcome {
        if !commit_gen.is_multiple_of(2) {
            return IdleCoverageMarkOutcome::Partial;
        }
        let same_gen_existing = {
            let Ok(guard) = self.idle_coverage.lock() else {
                return IdleCoverageMarkOutcome::Superseded;
            };
            match guard.as_ref() {
                Some(existing) if existing.commit_gen > commit_gen => {
                    return IdleCoverageMarkOutcome::Superseded;
                }
                Some(existing) if existing.commit_gen == commit_gen && existing.all_warmed => {
                    return IdleCoverageMarkOutcome::FullyCovered;
                }
                Some(existing) if existing.commit_gen == commit_gen => Some(Arc::clone(existing)),
                _ => None,
            }
        };
        if should_stop() {
            return IdleCoverageMarkOutcome::Stopped;
        }
        let mut acct_words: Option<Vec<u64>> = None;
        let mut slot_words: Option<Vec<u64>> = None;
        let mut any_marked = false;
        let mut any_new_bit = false;
        let mut all_covered_now = true;
        for (i, addr) in self.accounts.iter().enumerate() {
            if i & 63 == 0 && should_stop() {
                return IdleCoverageMarkOutcome::Stopped;
            }
            if same_gen_existing
                .as_ref()
                .is_some_and(|e| e.account_warmed_at(i))
            {
                any_marked = true;
            } else if walked_accounts.contains(addr) {
                any_marked = true;
                any_new_bit = true;
                let words =
                    acct_words.get_or_insert_with(|| vec![0u64; self.accounts.len().div_ceil(64)]);
                words[i >> 6] |= 1u64 << (i & 63);
            } else {
                all_covered_now = false;
            }
        }
        for (i, &(addr, key)) in self.slots.iter().enumerate() {
            if i & 63 == 0 && should_stop() {
                return IdleCoverageMarkOutcome::Stopped;
            }
            if same_gen_existing
                .as_ref()
                .is_some_and(|e| e.slot_warmed_at(i))
            {
                any_marked = true;
            } else if walked_slots.contains(&(addr, key)) {
                any_marked = true;
                any_new_bit = true;
                let words =
                    slot_words.get_or_insert_with(|| vec![0u64; self.slots.len().div_ceil(64)]);
                words[i >> 6] |= 1u64 << (i & 63);
            } else {
                all_covered_now = false;
            }
        }
        // If this handle already has a snapshot for `commit_gen` and no new bit changed, skip
        // locking and cloning completely.
        if same_gen_existing.is_some() && !any_new_bit && !all_covered_now {
            return IdleCoverageMarkOutcome::Partial;
        }
        let Ok(mut guard) = self.idle_coverage.lock() else {
            return IdleCoverageMarkOutcome::Superseded;
        };
        if let Some(existing) = guard.as_mut() {
            if existing.commit_gen > commit_gen {
                return IdleCoverageMarkOutcome::Superseded;
            }
            if existing.commit_gen == commit_gen {
                if existing.all_warmed {
                    return IdleCoverageMarkOutcome::FullyCovered;
                }
                if all_covered_now {
                    *guard = Some(Arc::new(IdleCoverageSnapshot {
                        commit_gen,
                        accounts: Box::new([]),
                        slots: Box::new([]),
                        warmed_accounts: self.accounts.len(),
                        warmed_slots: self.slots.len(),
                        all_warmed: true,
                    }));
                    return IdleCoverageMarkOutcome::FullyCovered;
                }
                let acct_changes = acct_words.as_ref().is_some_and(|src| {
                    existing.accounts.len() < src.len()
                        || existing
                            .accounts
                            .iter()
                            .zip(src.iter())
                            .any(|(&dst, &s)| (dst | s) != dst)
                });
                let slot_changes = slot_words.as_ref().is_some_and(|src| {
                    existing.slots.len() < src.len()
                        || existing
                            .slots
                            .iter()
                            .zip(src.iter())
                            .any(|(&dst, &s)| (dst | s) != dst)
                });
                if acct_changes || slot_changes {
                    let cov = Arc::make_mut(existing);
                    if let Some(src) = acct_words {
                        if cov.accounts.len() < src.len() {
                            let mut expanded = vec![0u64; src.len()];
                            expanded[..cov.accounts.len()].copy_from_slice(&cov.accounts);
                            cov.accounts = expanded.into_boxed_slice();
                        }
                        for (dst, s) in cov.accounts.iter_mut().zip(src.iter()) {
                            let added = (*s) & !(*dst);
                            *dst |= *s;
                            cov.warmed_accounts += added.count_ones() as usize;
                        }
                    }
                    if let Some(src) = slot_words {
                        if cov.slots.len() < src.len() {
                            let mut expanded = vec![0u64; src.len()];
                            expanded[..cov.slots.len()].copy_from_slice(&cov.slots);
                            cov.slots = expanded.into_boxed_slice();
                        }
                        for (dst, s) in cov.slots.iter_mut().zip(src.iter()) {
                            let added = (*s) & !(*dst);
                            *dst |= *s;
                            cov.warmed_slots += added.count_ones() as usize;
                        }
                    }
                    cov.all_warmed = cov.warmed_accounts >= self.accounts.len()
                        && cov.warmed_slots >= self.slots.len();
                    if cov.all_warmed {
                        cov.accounts = Box::new([]);
                        cov.slots = Box::new([]);
                        return IdleCoverageMarkOutcome::FullyCovered;
                    }
                }
                return IdleCoverageMarkOutcome::Partial;
            }
        }
        // No snapshot yet or `existing.commit_gen < commit_gen`: publish a fresh snapshot for
        // `commit_gen` atomically (never reusing bits from the superseded generation).
        if all_covered_now {
            *guard = Some(Arc::new(IdleCoverageSnapshot {
                commit_gen,
                accounts: Box::new([]),
                slots: Box::new([]),
                warmed_accounts: self.accounts.len(),
                warmed_slots: self.slots.len(),
                all_warmed: true,
            }));
            IdleCoverageMarkOutcome::FullyCovered
        } else if any_marked {
            let warmed_accounts = acct_words
                .as_ref()
                .map_or(0, |w| w.iter().map(|x| x.count_ones() as usize).sum());
            let warmed_slots = slot_words
                .as_ref()
                .map_or(0, |w| w.iter().map(|x| x.count_ones() as usize).sum());
            *guard = Some(Arc::new(IdleCoverageSnapshot {
                commit_gen,
                accounts: acct_words
                    .map(Vec::into_boxed_slice)
                    .unwrap_or_else(|| Box::new([])),
                slots: slot_words
                    .map(Vec::into_boxed_slice)
                    .unwrap_or_else(|| Box::new([])),
                warmed_accounts,
                warmed_slots,
                all_warmed: false,
            }));
            IdleCoverageMarkOutcome::Partial
        } else {
            *guard = None;
            IdleCoverageMarkOutcome::Partial
        }
    }

    /// Sets idle trie coverage directly for the specified account/slot indices at quiescent
    /// `commit_gen` in O(|acct_indices| + |slot_indices|) time without rescanning `self.accounts`
    /// or `self.slots`.
    pub fn mark_idle_coverage_indices_at(
        &self,
        acct_indices: &[usize],
        slot_indices: &[usize],
        commit_gen: u64,
    ) -> IdleCoverageMarkOutcome {
        if !commit_gen.is_multiple_of(2) {
            return IdleCoverageMarkOutcome::Partial;
        }
        let Ok(mut guard) = self.idle_coverage.lock() else {
            return IdleCoverageMarkOutcome::Superseded;
        };
        if let Some(existing) = guard.as_mut() {
            if existing.commit_gen > commit_gen {
                return IdleCoverageMarkOutcome::Superseded;
            }
            if existing.commit_gen == commit_gen {
                if existing.all_warmed {
                    return IdleCoverageMarkOutcome::FullyCovered;
                }
                let acct_changes = acct_indices
                    .iter()
                    .any(|&i| i < self.accounts.len() && !existing.account_warmed_at(i));
                let slot_changes = slot_indices
                    .iter()
                    .any(|&i| i < self.slots.len() && !existing.slot_warmed_at(i));
                if !acct_changes && !slot_changes {
                    return IdleCoverageMarkOutcome::Partial;
                }
                let cov = Arc::make_mut(existing);
                if acct_changes {
                    if cov.accounts.is_empty() && !self.accounts.is_empty() {
                        cov.accounts =
                            vec![0u64; self.accounts.len().div_ceil(64)].into_boxed_slice();
                    }
                    for &i in acct_indices {
                        if i < self.accounts.len() {
                            let mask = 1u64 << (i & 63);
                            let word = &mut cov.accounts[i >> 6];
                            if (*word & mask) == 0 {
                                *word |= mask;
                                cov.warmed_accounts += 1;
                            }
                        }
                    }
                }
                if slot_changes {
                    if cov.slots.is_empty() && !self.slots.is_empty() {
                        cov.slots = vec![0u64; self.slots.len().div_ceil(64)].into_boxed_slice();
                    }
                    for &i in slot_indices {
                        if i < self.slots.len() {
                            let mask = 1u64 << (i & 63);
                            let word = &mut cov.slots[i >> 6];
                            if (*word & mask) == 0 {
                                *word |= mask;
                                cov.warmed_slots += 1;
                            }
                        }
                    }
                }
                cov.all_warmed = cov.warmed_accounts >= self.accounts.len()
                    && cov.warmed_slots >= self.slots.len();
                if cov.all_warmed {
                    cov.accounts = Box::new([]);
                    cov.slots = Box::new([]);
                    return IdleCoverageMarkOutcome::FullyCovered;
                }
                return IdleCoverageMarkOutcome::Partial;
            }
        }
        // No snapshot yet or `existing.commit_gen < commit_gen`: build a fresh snapshot with only
        // the newly covered indices (allocating each bitmap only if at least one index is valid).
        let mut accounts = Vec::new();
        let mut warmed_accounts = 0usize;
        for &i in acct_indices {
            if i < self.accounts.len() {
                if accounts.is_empty() {
                    accounts.resize(self.accounts.len().div_ceil(64), 0u64);
                }
                let mask = 1u64 << (i & 63);
                let word = &mut accounts[i >> 6];
                if (*word & mask) == 0 {
                    *word |= mask;
                    warmed_accounts += 1;
                }
            }
        }
        let mut slots = Vec::new();
        let mut warmed_slots = 0usize;
        for &i in slot_indices {
            if i < self.slots.len() {
                if slots.is_empty() {
                    slots.resize(self.slots.len().div_ceil(64), 0u64);
                }
                let mask = 1u64 << (i & 63);
                let word = &mut slots[i >> 6];
                if (*word & mask) == 0 {
                    *word |= mask;
                    warmed_slots += 1;
                }
            }
        }
        let all_warmed = warmed_accounts >= self.accounts.len() && warmed_slots >= self.slots.len();
        if all_warmed {
            *guard = Some(Arc::new(IdleCoverageSnapshot {
                commit_gen,
                accounts: Box::new([]),
                slots: Box::new([]),
                warmed_accounts: self.accounts.len(),
                warmed_slots: self.slots.len(),
                all_warmed: true,
            }));
            IdleCoverageMarkOutcome::FullyCovered
        } else if warmed_accounts > 0 || warmed_slots > 0 {
            *guard = Some(Arc::new(IdleCoverageSnapshot {
                commit_gen,
                accounts: accounts.into_boxed_slice(),
                slots: slots.into_boxed_slice(),
                warmed_accounts,
                warmed_slots,
                all_warmed: false,
            }));
            IdleCoverageMarkOutcome::Partial
        } else {
            *guard = None;
            IdleCoverageMarkOutcome::Partial
        }
    }

    /// Like [`Self::mark_weak_if_covered_at_and_retain`], also pushing live handles that became
    /// fully covered at `commit_gen` into `newly_covered` so the idle prewarmer can retain
    /// bounded weak references and re-publish fresh coverage if a later trie commit invalidates
    /// `commit_gen` and triggers a bounded replay.
    pub fn mark_weak_if_covered_collecting(
        handles: &mut Vec<std::sync::Weak<Self>>,
        mut newly_covered: Option<&mut Vec<std::sync::Weak<Self>>>,
        walked_slots: &SeededHashSet<(Address, H256)>,
        walked_accounts: &SeededHashSet<Address>,
        commit_gen: u64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        if !commit_gen.is_multiple_of(2) {
            return;
        }
        let mut stopped = false;
        handles.retain(|weak| {
            if stopped {
                return true;
            }
            let Some(dirty) = weak.upgrade() else {
                return false;
            };
            match dirty.mark_idle_coverage_at(
                walked_slots,
                walked_accounts,
                commit_gen,
                should_stop,
            ) {
                IdleCoverageMarkOutcome::FullyCovered => {
                    if let Some(out) = newly_covered.as_deref_mut() {
                        out.push(weak.clone());
                    }
                    false
                }
                IdleCoverageMarkOutcome::Partial => true,
                IdleCoverageMarkOutcome::Superseded => false,
                IdleCoverageMarkOutcome::Stopped => {
                    stopped = true;
                    true
                }
            }
        });
    }

    /// Collects bounded unwarmed dirty trie keys from `hints` at `current_commit_gen` without
    /// requiring a [`WarmedTxs`] handle, so `SpeculativeTrieBatch`'s async dispatcher can also
    /// revalidate seeded hints if a trie commit lands while the warm-I/O job is queued or running.
    pub fn collect_unwarmed_trie_keys(
        hints: &[Arc<Self>],
        coinbase: Address,
        current_commit_gen: u64,
        remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> (Vec<(Address, H256)>, Vec<Address>) {
        Self::collect_unwarmed_trie_keys_excluding(
            hints,
            coinbase,
            current_commit_gen,
            None,
            None,
            remaining_budget,
            should_stop,
        )
    }

    /// Like [`Self::collect_unwarmed_trie_keys`], skipping any keys already present in
    /// `exclude_slots` / `exclude_accounts` (for example already-admitted keys during a
    /// post-commit revalidation pass) without spending either output budget or the distinct-key
    /// visit cap on repeated or already-admitted keys.
    pub fn collect_unwarmed_trie_keys_excluding(
        hints: &[Arc<Self>],
        coinbase: Address,
        current_commit_gen: u64,
        exclude_slots: Option<&SeededHashSet<(Address, H256)>>,
        exclude_accounts: Option<&SeededHashSet<Address>>,
        remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> (Vec<(Address, H256)>, Vec<Address>) {
        const MAX_SPECULATIVE_RAW_SCANS: usize = MAX_SPECULATIVE_WRITE_VISITS * 8;
        let (init_slots, init_accounts) = remaining_budget();
        if hints.is_empty() || (init_slots == 0 && init_accounts == 0) || should_stop() {
            return (Vec::new(), Vec::new());
        }
        let mut slots_out: SeededHashSet<(Address, H256)> = SeededHashSet::default();
        let mut accounts_out: SeededHashSet<Address> = SeededHashSet::default();
        let mut visited = 0usize;
        let mut raw_scans = 0usize;
        for dirty in hints {
            if should_stop()
                || visited >= MAX_SPECULATIVE_WRITE_VISITS
                || raw_scans >= MAX_SPECULATIVE_RAW_SCANS
            {
                break;
            }
            let (rem_s, rem_a) = remaining_budget();
            if slots_out.len() >= rem_s && accounts_out.len() >= rem_a {
                break;
            }
            if !dirty.coinbase_credit.is_zero()
                && accounts_out.len() < rem_a
                && !exclude_accounts.is_some_and(|ex| ex.contains(&coinbase))
            {
                accounts_out.insert(coinbase);
            }
            let coverage = dirty.coverage_snapshot_for(current_commit_gen);
            if !coverage.as_ref().is_some_and(|c| c.all_warmed) {
                dirty.extend_unwarmed_capped(
                    &mut slots_out,
                    &mut accounts_out,
                    exclude_slots,
                    exclude_accounts,
                    coverage.as_deref(),
                    remaining_budget,
                    &mut visited,
                    &mut raw_scans,
                    MAX_SPECULATIVE_RAW_SCANS,
                    should_stop,
                );
            }
        }
        (
            slots_out.into_iter().collect(),
            accounts_out.into_iter().collect(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn extend_unwarmed_capped(
        &self,
        slots_out: &mut SeededHashSet<(Address, H256)>,
        accounts_out: &mut SeededHashSet<Address>,
        exclude_slots: Option<&SeededHashSet<(Address, H256)>>,
        exclude_accounts: Option<&SeededHashSet<Address>>,
        coverage: Option<&IdleCoverageSnapshot>,
        remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
        visited: &mut usize,
        raw_scans: &mut usize,
        max_raw_scans: usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        let (mut max_slots, mut max_accounts) = remaining_budget();
        if (slots_out.len() >= max_slots && accounts_out.len() >= max_accounts)
            || *visited >= MAX_SPECULATIVE_WRITE_VISITS
            || *raw_scans >= max_raw_scans
            || should_stop()
        {
            return;
        }
        let mut acct_idx = 0usize;
        let mut acct_step = 0usize;
        while acct_idx < self.accounts.len() {
            if acct_step & 63 == 0 {
                if should_stop()
                    || *visited >= MAX_SPECULATIVE_WRITE_VISITS
                    || *raw_scans >= max_raw_scans
                {
                    return;
                }
                let (rs, ra) = remaining_budget();
                max_slots = max_slots.min(rs);
                max_accounts = max_accounts.min(ra);
            }
            if accounts_out.len() >= max_accounts
                || *visited >= MAX_SPECULATIVE_WRITE_VISITS
                || *raw_scans >= max_raw_scans
            {
                break;
            }
            if let Some(cov) = coverage {
                if (acct_idx & 63) == 0
                    && acct_idx + 64 <= self.accounts.len()
                    && cov.accounts.get(acct_idx >> 6).copied() == Some(u64::MAX)
                {
                    acct_idx += 64;
                    *raw_scans += 1;
                    acct_step += 1;
                    continue;
                }
                if cov.account_warmed_at(acct_idx) {
                    acct_idx += 1;
                    *raw_scans += 1;
                    acct_step += 1;
                    continue;
                }
            }
            let addr = self.accounts[acct_idx];
            acct_idx += 1;
            *raw_scans += 1;
            acct_step += 1;
            if exclude_accounts.is_some_and(|ex| ex.contains(&addr)) {
                continue;
            }
            if accounts_out.insert(addr) {
                *visited += 1;
            }
        }
        // All changed accounts AND all dirty-slot owners are already covered by the `accounts`
        // scan above (with independent per-account coverage bitmaps), so the slot scan only emits
        // uncovered `(addr, key)` pairs and never spends account budget on an already-warmed owner.
        let mut idx = 0usize;
        let mut step = 0usize;
        while idx < self.slots.len() {
            if step & 63 == 0 {
                if should_stop()
                    || *visited >= MAX_SPECULATIVE_WRITE_VISITS
                    || *raw_scans >= max_raw_scans
                {
                    return;
                }
                let (rs, _) = remaining_budget();
                max_slots = max_slots.min(rs);
            }
            if slots_out.len() >= max_slots
                || *visited >= MAX_SPECULATIVE_WRITE_VISITS
                || *raw_scans >= max_raw_scans
            {
                break;
            }
            if let Some(cov) = coverage {
                if (idx & 63) == 0
                    && idx + 64 <= self.slots.len()
                    && cov.slots.get(idx >> 6).copied() == Some(u64::MAX)
                {
                    idx += 64;
                    *raw_scans += 1;
                    step += 1;
                    continue;
                }
                if cov.slot_warmed_at(idx) {
                    idx += 1;
                    *raw_scans += 1;
                    step += 1;
                    continue;
                }
            }
            let (addr, key) = self.slots[idx];
            idx += 1;
            *raw_scans += 1;
            step += 1;
            if exclude_slots.is_some_and(|ex| ex.contains(&(addr, key))) {
                continue;
            }
            if slots_out.insert((addr, key)) {
                *visited += 1;
            }
        }
    }
}

/// Thread-safe entry- and byte-bounded map of pre-slot mempool-warmed transactions
/// (`tx_hash -> WarmedTx`) handed from the inter-slot mempool prewarmer to
/// `execute_block_pipeline`.
#[cfg(feature = "rayon")]
pub struct PrewarmedTxMap {
    inner: Mutex<PrewarmedTxMapInner>,
}

#[cfg(feature = "rayon")]
#[derive(Default)]
struct PrewarmedTxMapInner {
    map: SeededHashMap<H256, (WarmedTx, Option<Arc<PrewarmDirtyKeys>>, usize)>,
    total_bytes: usize,
}

#[cfg(feature = "rayon")]
impl Default for PrewarmedTxMap {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rayon")]
impl PrewarmedTxMap {
    const MAX_ENTRIES: usize = 4_096;
    const MAX_BYTES: usize = 32 * 1024 * 1024;

    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PrewarmedTxMapInner::default()),
        }
    }

    pub fn contains(&self, tx_hash: &H256) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .contains_key(tx_hash)
    }

    /// Inserts a captured pre-slot transaction into the map. When `track_dirty` is `true`
    /// (backends with an external read cache such as RocksDB), builds an immutable
    /// `Arc<PrewarmDirtyKeys>` owned solely by `self` and returns a `Weak<PrewarmDirtyKeys>`
    /// handle so idle-slot coverage marking runs completely lock-free without ever re-locking
    /// `self.inner` and without retaining replaced or evicted summaries outside `Self::MAX_BYTES`.
    /// Checks entry and byte admission before allocating the dirty summary and drops any replaced
    /// or rejected capture strictly outside `self.inner`.
    pub fn insert_returning_dirty(
        &self,
        tx_hash: H256,
        warmed: WarmedTx,
        track_dirty: bool,
    ) -> Option<std::sync::Weak<PrewarmDirtyKeys>> {
        // Reject mismatched map keys or non-prewarm captures without rewriting capture provenance
        // so a capture from transaction A can never be moved under transaction B's hash.
        if warmed.provenance.tx_hash != tx_hash || warmed.provenance.header_hash.is_some() {
            return None;
        }
        let dirty_bytes = if track_dirty {
            PrewarmDirtyKeys::estimate_bytes_for(&warmed)
        } else {
            0
        };
        let entry_bytes = warmed.estimated_bytes().saturating_add(dirty_bytes);
        if entry_bytes > Self::MAX_BYTES {
            return None;
        }
        // Quick admission pre-check before copying dirty keys into `PrewarmDirtyKeys`.
        let can_fit = {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, _, old_bytes)) = inner.map.get(&tx_hash) {
                inner
                    .total_bytes
                    .saturating_sub(*old_bytes)
                    .saturating_add(entry_bytes)
                    <= Self::MAX_BYTES
            } else {
                inner.map.len() < Self::MAX_ENTRIES
                    && inner.total_bytes.saturating_add(entry_bytes) <= Self::MAX_BYTES
            }
        };
        if !can_fit {
            return None;
        }
        let dirty = track_dirty.then(|| Arc::new(PrewarmDirtyKeys::from_warmed(&warmed)));
        let (handle, displaced) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, _, old_bytes)) = inner.map.get(&tx_hash) {
                let next_bytes = inner
                    .total_bytes
                    .saturating_sub(*old_bytes)
                    .saturating_add(entry_bytes);
                if next_bytes > Self::MAX_BYTES {
                    (None, Some((warmed, dirty, entry_bytes)))
                } else {
                    let handle = dirty.as_ref().map(Arc::downgrade);
                    inner.total_bytes = next_bytes;
                    let old = inner.map.insert(tx_hash, (warmed, dirty, entry_bytes));
                    (handle, old)
                }
            } else if inner.map.len() < Self::MAX_ENTRIES
                && inner.total_bytes.saturating_add(entry_bytes) <= Self::MAX_BYTES
            {
                let handle = dirty.as_ref().map(Arc::downgrade);
                inner.total_bytes = inner.total_bytes.saturating_add(entry_bytes);
                let old = inner.map.insert(tx_hash, (warmed, dirty, entry_bytes));
                (handle, old)
            } else {
                (None, Some((warmed, dirty, entry_bytes)))
            }
        };
        drop(displaced);
        handle
    }

    pub fn insert(&self, tx_hash: H256, warmed: WarmedTx) {
        let _ = self.insert_returning_dirty(tx_hash, warmed, true);
    }

    pub fn take(&self, tx_hash: &H256) -> Option<WarmedTx> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.map.remove(tx_hash).map(|(warmed, _, bytes)| {
            inner.total_bytes = inner.total_bytes.saturating_sub(bytes);
            warmed
        })
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Immutable execution provenance recorded strictly at capture time so a [`WarmedTx`] can never
/// be replayed for a different transaction, sender, chain ID, EVM fork/blob schedule, or block
/// header even if moved across containers or maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CaptureProvenance {
    tx_hash: H256,
    sender: Address,
    parent_hash: H256,
    chain_id: u64,
    fork: ethrex_common::types::Fork,
    blob_base_fee_update_fraction: u64,
    blob_max: u32,
    blob_target: u32,
    /// Exact verified block header hash (computed from current header fields, never stale
    /// `header.hash` OnceCell) for in-block captures (`None` for pre-slot mempool captures, which
    /// validate `parent_hash` + `PrewarmHeaderEnv` + `BlockEnvReads` instead).
    header_hash: Option<H256>,
}

impl CaptureProvenance {
    #[cfg(any(feature = "rayon", test))]
    #[inline]
    fn new(
        tx_hash: H256,
        sender: Address,
        parent_hash: H256,
        chain_id: u64,
        evm_config: &EVMConfig,
        header_hash: Option<H256>,
    ) -> Self {
        Self {
            tx_hash,
            sender,
            parent_hash,
            chain_id,
            fork: evm_config.fork,
            blob_base_fee_update_fraction: evm_config.blob_schedule.base_fee_update_fraction,
            blob_max: evm_config.blob_schedule.max,
            blob_target: evm_config.blob_schedule.target,
            header_hash,
        }
    }

    #[inline]
    fn matches_evm_config(&self, chain_id: u64, evm_config: &EVMConfig) -> bool {
        self.chain_id == chain_id
            && self.fork == evm_config.fork
            && self.blob_base_fee_update_fraction
                == evm_config.blob_schedule.base_fee_update_fraction
            && self.blob_max == evm_config.blob_schedule.max
            && self.blob_target == evm_config.blob_schedule.target
    }

    #[inline]
    fn matches_execution(
        &self,
        tx_hash: H256,
        sender: Address,
        parent_hash: H256,
        chain_id: u64,
        evm_config: &EVMConfig,
        verified_header_hash: H256,
    ) -> bool {
        self.tx_hash == tx_hash
            && self.sender == sender
            && self.parent_hash == parent_hash
            && self.matches_evm_config(chain_id, evm_config)
            && self.header_hash.is_none_or(|h| h == verified_header_hash)
    }
}

/// Weak identity handle to a specific live `Arc<dyn Database>` backing a capture or block
/// execution, preventing both cross-database store-read skipping and ABA pointer reuse without
/// retaining strong references to the database after execution finishes.
#[derive(Clone)]
struct WeakStoreRef(std::sync::Weak<dyn ethrex_levm::db::Database>);

impl WeakStoreRef {
    #[cfg(any(feature = "rayon", test))]
    #[inline]
    fn new(store: &Arc<dyn ethrex_levm::db::Database>) -> Self {
        Self(Arc::downgrade(store))
    }

    #[inline]
    fn matches(&self, store: &Arc<dyn ethrex_levm::db::Database>) -> bool {
        self.0
            .upgrade()
            .is_some_and(|live| Arc::ptr_eq(&live, store))
    }
}

impl std::fmt::Debug for WeakStoreRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WeakStoreRef")
            .field(&self.0.as_ptr().cast::<()>())
            .finish()
    }
}

/// A transaction the block warmer ran after its sender's earlier transactions of the block,
/// kept so execution can take its result instead of running it again: what it read, what it
/// changed, and its outcome.
pub struct WarmedTx {
    sender_nonce: Option<u64>,
    account_reads: Vec<AccountReadCheck>,
    /// Storage reads grouped by account address so `holds()` probes `db.current_accounts_state`
    /// once per contract instead of once per slot.
    slot_reads: AccountSlotReads,
    /// Accounts the transaction changed, with pre-captured before balance/nonce.
    accounts: Vec<AccountWrite>,
    /// Slots the transaction changed, sorted by `(address, key)` with pre- and post-values.
    slots: Vec<SlotWrite>,
    /// Code the transaction deployed.
    codes: Vec<Code>,
    /// What the transaction added to the coinbase's balance (its fee and any transfer).
    coinbase_credit: U256,
    /// When the transaction touched `coinbase` directly (e.g. MEV builder tip transfer),
    /// holds `coinbase`'s expected non-balance invariants and intermediate overflow bound so
    /// `holds()` can verify replay soundness without requiring an exact balance match.
    coinbase_touch: Option<CoinbaseTouchCheck>,
    /// Block-header opcodes (`COINBASE`, `TIMESTAMP`, `PREVRANDAO`, `GASLIMIT`) observed during
    /// execution, used to validate pre-slot mempool-warmed transactions.
    env_reads: BlockEnvReads,
    /// Addresses whose cold-access gas check ran out of gas before `get_account` ran (EIP-3651
    /// soundness guard when `header.coinbase != prewarm_env.coinbase`).
    cold_checked_addresses: Vec<Address>,
    /// Historical `(block_number, block_hash)` pairs observed via `BLOCKHASH`, validated
    /// unconditionally on replay against `db.store.get_block_hash(number)`.
    block_hash_reads: Vec<(u64, H256)>,
    /// Present only for transactions warmed before the real block header arrived (inter-slot
    /// mempool prewarmer); `None` for in-block Wave-1/Wave-2 transactions.
    prewarm_env: Option<PrewarmHeaderEnv>,
    /// True iff this transaction ran directly on an empty `GeneralizedDatabase` backed by the
    /// unmodified parent `store` (or an `OverlayDb` wrapping that same parent `store`), allowing
    /// `holds()` to skip `db.store` lookups for accounts/slots untouched by earlier txs when
    /// `base_parent_store` also matches `db.store`.
    base_is_parent_store: bool,
    /// Weak identity of the exact `Arc<dyn Database>` that produced this individual capture when
    /// `base_is_parent_store` is true, so a capture produced on database A (e.g. mempool prewarm)
    /// can never skip `db.store` validation when seeded into slots executing on database B.
    base_parent_store: Option<WeakStoreRef>,
    /// Precomputed receipt `logs_bloom` calculated in parallel on warmer threads.
    logs_bloom: Option<Bloom>,
    /// Immutable capture-time provenance (verified tx hash, recovered sender, chain ID, EVM
    /// config, and optional in-block header hash) verified before every replay.
    provenance: CaptureProvenance,
    report: ExecutionReport,
}

impl AccountReadCheck {
    #[inline]
    fn matches_fields(
        &self,
        nonce: u64,
        balance: U256,
        code_hash: H256,
        has_storage: bool,
        exists: bool,
        destroyed: bool,
    ) -> bool {
        let balance_holds = if self.exact_balance {
            balance == self.before.info.balance
        } else if self.is_sender {
            let zero_matches = balance.is_zero() == self.before.info.balance.is_zero();
            let floor_holds = self.min_balance.is_some_and(|min| balance >= min);
            let overflow_safe = self
                .max_balance_increase
                .is_none_or(|max_inc| balance.checked_add(max_inc).is_some());
            balance == self.before.info.balance || (zero_matches && floor_holds && overflow_safe)
        } else {
            let zero_matches = balance.is_zero() == self.before.info.balance.is_zero();
            let floor_holds = self.min_balance.is_none_or(|min| balance >= min);
            let overflow_safe = self
                .max_balance_increase
                .is_none_or(|max_inc| balance.checked_add(max_inc).is_some());
            zero_matches && floor_holds && overflow_safe
        };
        let nonce_holds = if self.exact_nonce {
            nonce == self.before.info.nonce
        } else {
            (nonce == 0) == (self.before.info.nonce == 0)
        };
        nonce_holds
            && code_hash == self.before.info.code_hash
            && balance_holds
            && has_storage == self.before.has_storage
            && exists == self.before.exists
            && !destroyed
    }
}

impl WarmedTx {
    /// Compiles raw `TxReads` into flat, cache-friendly check vectors while polling
    /// `should_stop` across account and storage read loops so cancelled speculative captures
    /// exit promptly without occupying Rayon workers.
    #[cfg(any(feature = "rayon", test))]
    fn compile_reads_with_cancel(
        reads: TxReads,
        sender: Address,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<CompiledReads> {
        let sender_nonce = reads.accounts.get(&sender).map(|a| a.info.nonce);
        let mut account_reads = Vec::with_capacity(reads.accounts.len());
        for (idx, (address, before)) in reads.accounts.into_iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return None;
            }
            let is_sender = address == sender;
            let exact_balance = reads.balances.contains(&address);
            let min_balance = reads.min_balances.get(&address).copied();
            let max_balance_increase = reads.max_balance_increases.get(&address).copied();
            let exact_nonce = is_sender || reads.nonces.contains(&address);
            account_reads.push(AccountReadCheck {
                address,
                before,
                is_sender,
                exact_balance,
                min_balance,
                max_balance_increase,
                exact_nonce,
            });
        }
        let mut by_addr: SeededHashMap<Address, Vec<(H256, U256)>> = Default::default();
        for (idx, ((addr, key), val)) in reads.slots.into_iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return None;
            }
            by_addr.entry(addr).or_default().push((key, val));
        }
        let mut slot_reads: AccountSlotReads = Vec::with_capacity(by_addr.len());
        for (idx, group) in by_addr.into_iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return None;
            }
            slot_reads.push(group);
        }
        Some(CompiledReads {
            sender_nonce,
            account_reads,
            slot_reads,
        })
    }

    #[cfg(test)]
    fn compile_reads(reads: TxReads, sender: Address) -> CompiledReads {
        Self::compile_reads_with_cancel(reads, sender, &|| false)
            .expect("non-cancellable compile_reads")
    }

    /// Takes the result of the transaction that just ran on `db` with `db.tx_reads` on, or
    /// `None` when it can't be replayed from its reads: the transaction depended on the
    /// coinbase's exact balance/nonce/code/storage, or touched an account whose storage a
    /// self-destruct cleared.
    #[cfg(all(feature = "rayon", test))]
    #[allow(clippy::too_many_arguments)]
    fn capture(
        db: &mut GeneralizedDatabase,
        report: ExecutionReport,
        sender: Address,
        coinbase: Address,
        coinbase_before: U256,
        base_is_parent_store: bool,
        prewarm_env: Option<PrewarmHeaderEnv>,
        provenance: CaptureProvenance,
        crypto: &dyn Crypto,
    ) -> Option<Self> {
        Self::capture_with_cancel(
            db,
            report,
            sender,
            coinbase,
            coinbase_before,
            base_is_parent_store,
            None,
            prewarm_env,
            provenance,
            crypto,
            &|| false,
        )
    }

    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn capture_with_cancel(
        db: &mut GeneralizedDatabase,
        report: ExecutionReport,
        sender: Address,
        coinbase: Address,
        coinbase_before: U256,
        base_is_parent_store: bool,
        base_parent_store_override: Option<&Arc<dyn Database>>,
        prewarm_env: Option<PrewarmHeaderEnv>,
        provenance: CaptureProvenance,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Self> {
        // Bind reusable speculative captures strictly to native execution crypto so a custom
        // provider with different precompiles or EIP-7702 recovery can never produce a capture
        // that native execution replays.
        if !crypto.is_native_crypto() || should_stop() {
            return None;
        }
        let mut reads = db.tx_reads.take()?;
        if reads.inconsistent_block_hash_read {
            return None;
        }
        let env_reads = reads.env;
        let block_hash_reads: Vec<(u64, H256)> = std::mem::take(&mut reads.block_hashes)
            .into_iter()
            .collect();
        let cold_checked_addresses: Vec<Address> = if prewarm_env.is_some() {
            let raw = std::mem::take(&mut reads.cold_checked_addresses);
            let mut out = Vec::with_capacity(raw.len());
            for (idx, addr) in raw.into_iter().enumerate() {
                if idx & 63 == 0 && should_stop() {
                    return None;
                }
                out.push(addr);
            }
            out
        } else {
            Vec::new()
        };
        let destroyed = |status: &AccountStatus| {
            matches!(
                status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            )
        };
        let mut coinbase_touch_meta = None;
        if let Some(before) = reads.accounts.get(&coinbase) {
            if coinbase == sender
                || reads.balances.contains(&coinbase)
                || reads.nonces.contains(&coinbase)
            {
                return None;
            }
            for (idx, &(addr, _)) in reads.slots.keys().enumerate() {
                if idx & 63 == 0 && should_stop() {
                    return None;
                }
                if addr == coinbase {
                    return None;
                }
            }
            let after = db.current_accounts_state.get(&coinbase)?;
            if destroyed(&before.status)
                || destroyed(&after.status)
                || before.info.code_hash != *EMPTY_KECCAK_HASH
                || after.info.code_hash != *EMPTY_KECCAK_HASH
                || !before.exists
                || !after.exists
                || before.info.balance.is_zero()
                || after.info.balance.is_zero()
                || after.info.nonce != before.info.nonce
                || after.has_storage != before.has_storage
            {
                return None;
            }
            let recorded_max_inc = reads
                .max_balance_increases
                .get(&coinbase)
                .copied()
                .unwrap_or(U256::zero());
            coinbase_touch_meta =
                Some((before.has_storage, before.info.nonce == 0, recorded_max_inc));
        }
        reads.accounts.remove(&coinbase);
        let mut accounts = Vec::new();
        let mut codes = Vec::new();
        for (idx, (address, before)) in reads.accounts.iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return None;
            }
            let after = db.current_accounts_state.get(address)?;
            if destroyed(&before.status) || destroyed(&after.status) {
                return None;
            }
            let after = AccountSnapshot::of(after);
            if after == *before {
                continue;
            }
            if after.info.code_hash != before.info.code_hash {
                codes.push(db.codes.get(&after.info.code_hash)?.clone());
            }
            accounts.push(AccountWrite {
                address: *address,
                before_balance: before.info.balance,
                before_nonce: before.info.nonce,
                after,
            });
        }
        // Decline oversized speculative captures before allocating or sorting for every caller
        // (prewarm, Head, Wave-1, and Wave-2) so a write-heavy tx cannot allocate an unbounded
        // write buffer or hold a Rayon worker across an uninterruptible sort after cancellation.
        const MAX_SPECULATIVE_CAPTURE_SORT_SLOTS: usize = 8_192;
        let mut slots = Vec::new();
        for (idx, (&(address, key), &before)) in reads.slots.iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return None;
            }
            let after = *db.current_accounts_state.get(&address)?.storage.get(&key)?;
            if after != before {
                if slots.len() >= MAX_SPECULATIVE_CAPTURE_SORT_SLOTS {
                    return None;
                }
                slots.push(SlotWrite {
                    address,
                    key,
                    before,
                    after,
                });
            }
        }
        if should_stop() {
            return None;
        }
        // Sort by `(address, key)` in parallel on the warmer thread so `apply()` does a single
        // `db.get_account_mut(address)` and `initial_accounts_state` lookup per contract.
        slots.sort_unstable_by_key(|s| (s.address, s.key));
        if should_stop() {
            return None;
        }
        let coinbase_after = coinbase_balance(db, coinbase).ok()?;
        let coinbase_credit = coinbase_after.checked_sub(coinbase_before)?;
        let coinbase_touch =
            coinbase_touch_meta.map(|(has_storage, nonce_is_zero, recorded_max_inc)| {
                CoinbaseTouchCheck {
                    has_storage,
                    nonce_is_zero,
                    max_balance_increase: recorded_max_inc.max(coinbase_credit),
                }
            });
        let CompiledReads {
            sender_nonce,
            account_reads,
            slot_reads,
        } = Self::compile_reads_with_cancel(reads, sender, should_stop)?;
        let mut bloom = Bloom::zero();
        for log_chunk in report.logs.chunks(32) {
            if should_stop() {
                return None;
            }
            bloom.accrue_bloom(&bloom_from_logs(log_chunk, crypto));
        }
        if should_stop() {
            return None;
        }
        let logs_bloom = Some(bloom);
        // Block replay never reads `report.output`; drop it before storing to bound memory.
        let mut report = report;
        report.output = Bytes::new();
        let base_parent_store = base_is_parent_store
            .then(|| WeakStoreRef::new(base_parent_store_override.unwrap_or(&db.store)));
        Some(Self {
            sender_nonce,
            account_reads,
            slot_reads,
            accounts,
            slots,
            codes,
            coinbase_credit,
            coinbase_touch,
            env_reads,
            cold_checked_addresses,
            block_hash_reads,
            prewarm_env,
            base_is_parent_store,
            base_parent_store,
            logs_bloom,
            provenance,
            report,
        })
    }

    /// Streams this capture's dirty storage slots and changed accounts into `sink` in bounded
    /// candidate chunks so duplicates discarded by the sink never waste real remaining capacity,
    /// while still enforcing `MAX_SPECULATIVE_WRITE_VISITS` and polling `should_stop`.
    #[cfg(feature = "rayon")]
    fn stream_dirty_trie_keys_to_sink(
        &self,
        sink: &dyn WarmWritesSink,
        visited: &mut usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        const CHUNK_SLOTS: usize = 64;
        const CHUNK_ACCOUNTS: usize = 32;
        let (mut rem_slots, mut rem_accounts) = sink.remaining_budget();
        if (rem_slots == 0 && rem_accounts == 0)
            || *visited >= MAX_SPECULATIVE_WRITE_VISITS
            || should_stop()
        {
            return;
        }
        let mut slots_buf: Vec<(Address, H256)> = Vec::new();
        let mut accounts_buf: Vec<Address> = Vec::new();
        let flush = |slots_buf: &mut Vec<(Address, H256)>,
                     accounts_buf: &mut Vec<Address>,
                     rem_slots: &mut usize,
                     rem_accounts: &mut usize| {
            if !slots_buf.is_empty() || !accounts_buf.is_empty() {
                sink.on_event(WarmWritesEvent::Batch {
                    slots: std::mem::take(slots_buf),
                    accounts: std::mem::take(accounts_buf),
                });
                let (rs, ra) = sink.remaining_budget();
                *rem_slots = rs;
                *rem_accounts = ra;
            }
        };

        for (i, account) in self.accounts.iter().enumerate() {
            if i & 63 == 0 {
                if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    break;
                }
                let (rs, ra) = sink.remaining_budget();
                rem_slots = rs;
                rem_accounts = ra;
            }
            if rem_accounts == 0 || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                break;
            }
            *visited += 1;
            accounts_buf.push(account.address);
            if accounts_buf.len() >= rem_accounts.min(CHUNK_ACCOUNTS) {
                flush(
                    &mut slots_buf,
                    &mut accounts_buf,
                    &mut rem_slots,
                    &mut rem_accounts,
                );
            }
        }
        let mut prev_slot_addr: Option<Address> = None;
        let mut idx = 0usize;
        let mut step = 0usize;
        while idx < self.slots.len() {
            if step & 63 == 0 {
                if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    break;
                }
                let (rs, ra) = sink.remaining_budget();
                rem_slots = rs;
                rem_accounts = ra;
            }
            if (rem_slots == 0 && rem_accounts == 0) || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                break;
            }
            let slot = &self.slots[idx];
            *visited += 1;
            step += 1;
            if prev_slot_addr != Some(slot.address) {
                prev_slot_addr = Some(slot.address);
                if rem_accounts > 0 {
                    accounts_buf.push(slot.address);
                    if accounts_buf.len() >= rem_accounts.min(CHUNK_ACCOUNTS) {
                        flush(
                            &mut slots_buf,
                            &mut accounts_buf,
                            &mut rem_slots,
                            &mut rem_accounts,
                        );
                    }
                }
            }
            if rem_slots > 0 {
                slots_buf.push((slot.address, slot.key));
                idx += 1;
                if slots_buf.len() >= rem_slots.min(CHUNK_SLOTS) {
                    flush(
                        &mut slots_buf,
                        &mut accounts_buf,
                        &mut rem_slots,
                        &mut rem_accounts,
                    );
                }
            } else {
                // Slot cap genuinely exhausted in the sink: skip this contract's sorted slots.
                let addr = slot.address;
                let rest = &self.slots[idx..];
                let skip = rest.partition_point(|s| s.address == addr);
                idx += skip.max(1);
            }
        }
        if !should_stop() {
            flush(
                &mut slots_buf,
                &mut accounts_buf,
                &mut rem_slots,
                &mut rem_accounts,
            );
        }
    }

    /// Appends this capture's dirty storage slots and changed accounts (including contracts whose
    /// storage changed without a balance/nonce/code change) into caller-provided deduplication sets,
    /// dynamically re-reading the sink's lock-free `remaining_budget`, capping total entries visited,
    /// skipping single-contract tails in O(log N) once the slot cap is full, and polling
    /// `should_stop` during extraction.
    #[cfg(all(test, feature = "rayon"))]
    fn extend_dirty_trie_keys_capped(
        &self,
        slots_out: &mut SeededHashSet<(Address, H256)>,
        accounts_out: &mut SeededHashSet<Address>,
        remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
        visited: &mut usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        let (mut max_slots, mut max_accounts) = remaining_budget();
        if (slots_out.len() >= max_slots && accounts_out.len() >= max_accounts)
            || *visited >= MAX_SPECULATIVE_WRITE_VISITS
            || should_stop()
        {
            return;
        }
        for (i, account) in self.accounts.iter().enumerate() {
            if i & 63 == 0 {
                if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    return;
                }
                let (rs, ra) = remaining_budget();
                max_slots = max_slots.min(rs);
                max_accounts = max_accounts.min(ra);
            }
            if accounts_out.len() >= max_accounts || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                break;
            }
            *visited += 1;
            accounts_out.insert(account.address);
        }
        // `self.slots` is sorted by `(address, key)`, so consecutive slots of the same contract
        // avoid repeated hash-set probes and once `slots_out` reaches `max_slots` we jump straight
        // to the next contract address via `partition_point` in O(log N).
        let mut prev_slot_addr: Option<Address> = None;
        let mut idx = 0usize;
        let mut step = 0usize;
        while idx < self.slots.len() {
            if step & 63 == 0 {
                if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    return;
                }
                let (rs, ra) = remaining_budget();
                max_slots = max_slots.min(rs);
                max_accounts = max_accounts.min(ra);
            }
            if (slots_out.len() >= max_slots && accounts_out.len() >= max_accounts)
                || *visited >= MAX_SPECULATIVE_WRITE_VISITS
            {
                break;
            }
            let slot = &self.slots[idx];
            *visited += 1;
            step += 1;
            if prev_slot_addr != Some(slot.address) {
                prev_slot_addr = Some(slot.address);
                if accounts_out.len() < max_accounts {
                    accounts_out.insert(slot.address);
                }
            }
            if slots_out.len() < max_slots {
                slots_out.insert((slot.address, slot.key));
                idx += 1;
            } else {
                // Slot cap reached: skip the rest of this contract's sorted slots in O(log N).
                let addr = slot.address;
                let rest = &self.slots[idx..];
                let skip = rest.partition_point(|s| s.address == addr);
                idx += skip.max(1);
            }
        }
    }

    /// Returns the dirty storage slots and changed accounts (including contracts whose storage
    /// changed without a balance/nonce/code change) for speculative trie-path prefetching,
    /// bounded to `(max_slots, max_accounts)` using seeded deduplication against HashDoS.
    #[cfg(all(test, feature = "rayon"))]
    pub fn dirty_trie_keys_capped(
        &self,
        max_slots: usize,
        max_accounts: usize,
    ) -> (Vec<(Address, H256)>, Vec<Address>) {
        let mut slots = SeededHashSet::default();
        let mut accounts = SeededHashSet::default();
        let mut visited = 0usize;
        self.extend_dirty_trie_keys_capped(
            &mut slots,
            &mut accounts,
            &|| (max_slots, max_accounts),
            &mut visited,
            &|| false,
        );
        (slots.into_iter().collect(), accounts.into_iter().collect())
    }

    /// Convenience wrapper over [`Self::dirty_trie_keys_capped`] for tests.
    #[cfg(all(test, feature = "rayon"))]
    pub fn dirty_trie_keys(&self) -> (Vec<(Address, H256)>, Vec<Address>) {
        self.dirty_trie_keys_capped(usize::MAX, usize::MAX)
    }

    /// Approximate heap footprint in bytes for bounding retained pre-slot snapshots.
    #[cfg(feature = "rayon")]
    fn estimated_bytes(&self) -> usize {
        // Include map-entry overhead plus Vec capacities and full `Code::size()` (padded
        // dispatch buffer + jumpdest bitmap) so the 32 MiB cap does not undercount.
        let mut bytes = std::mem::size_of::<Self>()
            + 64
            + self.account_reads.capacity() * std::mem::size_of::<AccountReadCheck>()
            + self.accounts.capacity() * std::mem::size_of::<AccountWrite>()
            + self.slots.capacity() * std::mem::size_of::<SlotWrite>()
            + self.cold_checked_addresses.capacity() * std::mem::size_of::<Address>()
            + self.block_hash_reads.capacity() * std::mem::size_of::<(u64, H256)>()
            + self.slot_reads.capacity() * std::mem::size_of::<(Address, Vec<(H256, U256)>)>()
            + self.codes.capacity() * std::mem::size_of::<Code>()
            + self.report.output.len();
        for (_, slots) in &self.slot_reads {
            bytes = bytes.saturating_add(slots.capacity() * std::mem::size_of::<(H256, U256)>());
        }
        for code in &self.codes {
            bytes = bytes.saturating_add(code.size());
        }
        bytes = bytes.saturating_add(self.report.logs.capacity() * std::mem::size_of::<Log>());
        for log in &self.report.logs {
            bytes = bytes.saturating_add(
                log.topics.capacity() * std::mem::size_of::<H256>() + log.data.len(),
            );
        }
        bytes
    }

    /// Static header-only compatibility check for pre-slot mempool-warmed transactions.
    /// Returns `true` for all in-block warmed transactions (`prewarm_env == None`).
    /// For pre-slot transactions, verifies deterministic block fields (`number`,
    /// `base_fee_per_gas`, `excess_blob_gas`, effective `base_blob_fee_per_gas`),
    /// `tx.gas_limit <= header.gas_limit`, every observed block-env opcode (`TIMESTAMP`,
    /// `GASLIMIT`, `PREVRANDAO`, `COINBASE`), and EIP-3651 warm-coinbase isolation whenever
    /// `header.coinbase != env.coinbase`.
    fn prewarm_env_compatible(
        &self,
        header: &BlockHeader,
        base_blob_fee_per_gas: U256,
        tx: &Transaction,
    ) -> bool {
        let Some(env) = self.prewarm_env else {
            return true;
        };
        if header.number != env.number
            || header.base_fee_per_gas != env.base_fee_per_gas
            || header.excess_blob_gas != env.excess_blob_gas
            || base_blob_fee_per_gas != env.base_blob_fee_per_gas
            || tx.gas_limit() > header.gas_limit
        {
            return false;
        }
        if self.env_reads.used_timestamp && header.timestamp != env.timestamp {
            return false;
        }
        if self.env_reads.used_gaslimit && header.gas_limit != env.gas_limit {
            return false;
        }
        if self.env_reads.used_prevrandao && header.prev_randao != env.prev_randao {
            return false;
        }
        if header.coinbase != env.coinbase
            && (self.env_reads.used_coinbase
                || self.coinbase_touch.is_some()
                || self
                    .account_reads
                    .iter()
                    .any(|r| r.address == header.coinbase)
                || self.slot_reads.iter().any(|(a, _)| *a == header.coinbase)
                || self.cold_checked_addresses.contains(&header.coinbase))
        {
            return false;
        }
        true
    }

    #[inline]
    fn matches_provenance(
        &self,
        tx_hash: H256,
        sender: Address,
        parent_hash: H256,
        chain_id: u64,
        evm_config: &EVMConfig,
        verified_header_hash: H256,
    ) -> bool {
        self.provenance.matches_execution(
            tx_hash,
            sender,
            parent_hash,
            chain_id,
            evm_config,
            verified_header_hash,
        )
    }

    /// Whether `db` holds what the transaction read, so running it there would give the
    /// same result. Strictly read-only on `db`: never pollutes `current_accounts_state` or
    /// `initial_accounts_state` with read-only accounts/slots, and skips `db.store` probes
    /// entirely for untouched contracts when the warmer ran on the exact same parent `store`.
    fn holds(
        &self,
        db: &GeneralizedDatabase,
        tx: &Transaction,
        header: &BlockHeader,
        base_blob_fee_per_gas: U256,
        same_parent_store: bool,
    ) -> Result<bool, EvmError> {
        let coinbase = header.coinbase;
        // The warmer ran it with the nonce check off.
        if self.sender_nonce != Some(tx.nonce()) {
            return Ok(false);
        }
        if !self.prewarm_env_compatible(header, base_blob_fee_per_gas, tx) {
            return Ok(false);
        }
        if let Some(env) = self.prewarm_env
            && coinbase != env.coinbase
        {
            // Verify live coinbase state when crediting a different builder than prewarmed:
            // must not be destroyed, must not overflow balance, and if credit is 0 must already
            // exist so EIP-161 empty-account touch semantics cannot diverge.
            let cached = db
                .current_accounts_state
                .get(&coinbase)
                .or_else(|| db.initial_accounts_state.get(&coinbase));
            let (exists, balance, destroyed) = if let Some(cb) = cached {
                (
                    cb.exists,
                    cb.info.balance,
                    matches!(
                        cb.status,
                        AccountStatus::Destroyed | AccountStatus::DestroyedModified
                    ),
                )
            } else {
                let state = db.store.get_account_state(coinbase)?;
                let is_default = state == ethrex_common::types::AccountState::default();
                (!is_default, state.balance, false)
            };
            if destroyed
                || balance.checked_add(self.coinbase_credit).is_none()
                || (self.coinbase_credit.is_zero() && !exists)
            {
                return Ok(false);
            }
        }
        // Always validate every recorded `BLOCKHASH` read against the live execution database.
        for &(number, expected_hash) in &self.block_hash_reads {
            if db.store.get_block_hash(number)? != expected_hash {
                return Ok(false);
            }
        }

        // Skipping the store for keys the block has not touched relies on an invariant:
        // a `WarmedTx` captured with `base_is_parent_store == true` read only parent-state
        // values from the EXACT same `Arc<dyn Database>` instance (`base_parent_store`).
        // That includes the Wave-2 re-warms and the Wave-1 fallback that read through
        // `OverlayDb` (`cid > 1`), which is sound only because every value published to the
        // overlay is the canonical post-transaction value of a committed earlier transaction,
        // and written keys are never evicted from the initial state for the rest of the block.
        // A capture produced on a different database (e.g. mempool prewarm seeded into another
        // `WarmedTxs`) always validates untouched reads against `db.store`.
        let capture_same_store = self
            .base_parent_store
            .as_ref()
            .is_some_and(|store| store.matches(&db.store));
        let skip_store = same_parent_store
            && self.base_is_parent_store
            && capture_same_store
            && db.shared_base.is_none()
            && db.lazy_bal.is_none();

        // Check storage slots first: ~95% of conflicts are storage-slot conflicts, so checking
        // them before account reads rejects conflicts immediately with minimal lookups.
        for (address, slots) in &self.slot_reads {
            let cur = db.current_accounts_state.get(address);
            if let Some(cur_acct) = cur {
                let cur_destroyed = matches!(
                    cur_acct.status,
                    AccountStatus::Destroyed | AccountStatus::DestroyedModified
                );
                let mut init_cached: Option<Option<&ethrex_levm::account::LevmAccount>> = None;
                for &(key, before) in slots {
                    if let Some(&val) = cur_acct.storage.get(&key) {
                        if val != before {
                            return Ok(false);
                        }
                    } else if cur_destroyed {
                        if !before.is_zero() {
                            return Ok(false);
                        }
                    } else {
                        let init = *init_cached
                            .get_or_insert_with(|| db.initial_accounts_state.get(address));
                        if let Some(&val) = init.and_then(|a| a.storage.get(&key)) {
                            if val != before {
                                return Ok(false);
                            }
                        } else if !skip_store
                            && db.store.get_storage_value(*address, key)? != before
                        {
                            return Ok(false);
                        }
                    }
                }
            } else if let Some(init_acct) = db.initial_accounts_state.get(address) {
                let init_destroyed = matches!(
                    init_acct.status,
                    AccountStatus::Destroyed | AccountStatus::DestroyedModified
                );
                for &(key, before) in slots {
                    if let Some(&val) = init_acct.storage.get(&key) {
                        if val != before {
                            return Ok(false);
                        }
                    } else if init_destroyed {
                        if !before.is_zero() {
                            return Ok(false);
                        }
                    } else if !skip_store && db.store.get_storage_value(*address, key)? != before {
                        return Ok(false);
                    }
                }
            } else if !skip_store {
                for &(key, before) in slots {
                    if db.store.get_storage_value(*address, key)? != before {
                        return Ok(false);
                    }
                }
            }
        }

        for read in &self.account_reads {
            let cached = db
                .current_accounts_state
                .get(&read.address)
                .or_else(|| db.initial_accounts_state.get(&read.address));
            if let Some(account) = cached {
                let destroyed = matches!(
                    account.status,
                    AccountStatus::Destroyed | AccountStatus::DestroyedModified
                );
                if !read.matches_fields(
                    account.info.nonce,
                    account.info.balance,
                    account.info.code_hash,
                    account.has_storage,
                    account.exists,
                    destroyed,
                ) {
                    return Ok(false);
                }
            } else if !skip_store {
                let state = db.store.get_account_state(read.address)?;
                let is_default = state == ethrex_common::types::AccountState::default();
                if !read.matches_fields(
                    state.nonce,
                    state.balance,
                    state.code_hash,
                    state.storage_root != *EMPTY_TRIE_HASH,
                    !is_default,
                    false,
                ) {
                    return Ok(false);
                }
            }
        }

        if let Some(check) = self.coinbase_touch {
            let cached = db
                .current_accounts_state
                .get(&coinbase)
                .or_else(|| db.initial_accounts_state.get(&coinbase));
            let (code_hash, exists, balance, nonce, has_storage, destroyed) =
                if let Some(cb) = cached {
                    (
                        cb.info.code_hash,
                        cb.exists,
                        cb.info.balance,
                        cb.info.nonce,
                        cb.has_storage,
                        matches!(
                            cb.status,
                            AccountStatus::Destroyed | AccountStatus::DestroyedModified
                        ),
                    )
                } else {
                    let state = db.store.get_account_state(coinbase)?;
                    let is_default = state == ethrex_common::types::AccountState::default();
                    (
                        state.code_hash,
                        !is_default,
                        state.balance,
                        state.nonce,
                        state.storage_root != *EMPTY_TRIE_HASH,
                        false,
                    )
                };
            if code_hash != *ethrex_common::constants::EMPTY_KECCAK_HASH
                || !exists
                || balance.is_zero()
                || (nonce == 0) != check.nonce_is_zero
                || has_storage != check.has_storage
                || destroyed
                || balance
                    .checked_add(check.max_balance_increase.max(self.coinbase_credit))
                    .is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Fast staleness check against committed writes in `log` up to `cid`: returns `true`
    /// if any read account or storage slot already diverges from `log`, so a Wave-2 worker
    /// should re-warm this transaction against `cid` before execution reaches it.
    #[cfg(feature = "rayon")]
    fn is_stale_with_log(&self, log: &OverlayLog, cid: usize, coinbase: Address) -> bool {
        for (address, slots) in &self.slot_reads {
            let cleared = log.latest_clear(*address, cid);
            for &(key, before) in slots {
                if let Some((slot_cid, val)) = log.latest_slot(*address, key, cid) {
                    let effective = if cleared.is_none_or(|c| slot_cid >= c) {
                        val
                    } else {
                        U256::zero()
                    };
                    if effective != before {
                        return true;
                    }
                } else if cleared.is_some() && !before.is_zero() {
                    return true;
                }
            }
        }
        for read in &self.account_reads {
            if let Some(acct) = log.latest_account(read.address, cid)
                && !read.matches_fields(
                    acct.nonce,
                    acct.balance,
                    acct.code_hash,
                    acct.has_storage,
                    acct.exists,
                    acct.destroyed,
                )
            {
                return true;
            }
        }
        if let Some(check) = self.coinbase_touch
            && let Some(cb) = log.latest_account(coinbase, cid)
            && (cb.code_hash != *EMPTY_KECCAK_HASH
                || !cb.exists
                || cb.balance.is_zero()
                || (cb.nonce == 0) != check.nonce_is_zero
                || cb.has_storage != check.has_storage
                || cb.destroyed
                || cb
                    .balance
                    .checked_add(check.max_balance_increase.max(self.coinbase_credit))
                    .is_none())
        {
            return true;
        }
        false
    }

    /// Writes the transaction's changes to `db`, which [`Self::holds`] its reads, appends any
    /// modified account snapshots to `overlay.pending_accounts` and flushes to `overlay` when
    /// storage/code changed (or periodically), and returns its report and precomputed logs bloom.
    fn apply(
        self,
        db: &mut GeneralizedDatabase,
        coinbase: Address,
        #[cfg(feature = "rayon")] overlay: Option<OverlayPublishBuf<'_>>,
        #[cfg(not(feature = "rayon"))] _overlay: Option<&()>,
    ) -> Result<(ExecutionReport, Option<Bloom>), EvmError> {
        #[cfg(feature = "rayon")]
        let mut overlay_state = overlay;
        for write in self.accounts {
            let address = write.address;
            let before = write.before_balance;
            let before_nonce = write.before_nonce;
            let after = write.after;
            let account = db.get_account_mut(address)?;
            // The transaction's change to the balance, on top of the balance execution has.
            let balance = if after.info.balance >= before {
                account
                    .info
                    .balance
                    .checked_add(after.info.balance - before)
            } else {
                account
                    .info
                    .balance
                    .checked_sub(before - after.info.balance)
            }
            .ok_or_else(|| EvmError::Custom("warmed balance change out of range".to_string()))?;
            // Preserve the account's current nonce when this transaction did not modify it
            // (e.g. crediting a hot wallet that also sent an earlier tx in the same block).
            let nonce = if after.info.nonce != before_nonce {
                after.info.nonce
            } else {
                account.info.nonce
            };
            account.info = ethrex_common::types::AccountInfo {
                balance,
                nonce,
                ..after.info
            };
            account.has_storage = after.has_storage;
            account.exists = after.exists;
            #[cfg(feature = "rayon")]
            if let Some(buf) = overlay_state.as_mut() {
                buf.pending_accounts
                    .push((address, OverlayAccount::of(account)));
            }
        }
        let mut i = 0;
        while i < self.slots.len() {
            let address = self.slots[i].address;
            let mut end = i + 1;
            while end < self.slots.len() && self.slots[end].address == address {
                end += 1;
            }
            let group = &self.slots[i..end];
            {
                let account = db.get_account_mut(address)?;
                if group.len() > 1 {
                    account.storage.reserve(group.len());
                }
                for slot in group {
                    account.storage.insert(slot.key, slot.after);
                }
            }
            db.mark_storage_dirty_keys(address, group.iter().map(|slot| slot.key));
            // Maintain the `get_state_transitions_tx` diff invariant: every key in
            // `current.storage` must exist in `initial.storage` with its pre-batch baseline.
            // `holds()` verified `slot.before` matches the pre-tx value, so inserting only when
            // absent preserves any earlier pre-batch baseline in `initial`.
            if let Some(init) = db.initial_accounts_state.get_mut(&address) {
                if group.len() > 1 {
                    init.storage.reserve(group.len());
                }
                for slot in group {
                    init.storage.entry(slot.key).or_insert(slot.before);
                }
            }
            i = end;
        }
        for code in &self.codes {
            db.codes.entry(code.hash).or_insert_with(|| code.clone());
            #[cfg(feature = "rayon")]
            if let Some(buf) = overlay_state.as_mut() {
                buf.published_codes.insert(code.hash);
            }
        }
        if self.coinbase_credit.is_zero() {
            db.get_account(coinbase)?;
        } else {
            let account = db.get_account_mut(coinbase)?;
            account.info.balance = account
                .info
                .balance
                .checked_add(self.coinbase_credit)
                .ok_or_else(|| EvmError::Custom("coinbase balance overflow".to_string()))?;
            #[cfg(feature = "rayon")]
            if let Some(buf) = overlay_state.as_mut() {
                buf.pending_accounts
                    .push((coinbase, OverlayAccount::of(account)));
            }
        }
        #[cfg(feature = "rayon")]
        if let Some(buf) = overlay_state {
            let has_new = !self.slots.is_empty() || !self.codes.is_empty();
            if has_new || !buf.pending_slots.is_empty() || !buf.pending_codes.is_empty() {
                if buf.pending_slots.is_empty() && buf.pending_codes.is_empty() {
                    if buf.overlay.try_publish_iter(
                        buf.pending_accounts,
                        self.slots.iter().map(|s| ((s.address, s.key), s.after)),
                        &self.codes,
                        false,
                    ) {
                        buf.pending_accounts.clear();
                        *buf.acct_only_count = 0;
                        *buf.deferred_count = 0;
                    } else {
                        buf.pending_slots
                            .extend(self.slots.iter().map(|s| ((s.address, s.key), s.after)));
                        buf.pending_codes.extend(self.codes.iter().cloned());
                        *buf.deferred_count += 1;
                    }
                } else {
                    buf.pending_slots
                        .extend(self.slots.iter().map(|s| ((s.address, s.key), s.after)));
                    buf.pending_codes.extend(self.codes.iter().cloned());
                    let force = *buf.deferred_count >= OVERLAY_MAX_DEFERRED_PUBLISHES
                        || buf.pending_slots.len() >= OVERLAY_MAX_DEFERRED_SLOTS;
                    if buf.overlay.try_publish_iter(
                        buf.pending_accounts,
                        buf.pending_slots.iter().copied(),
                        buf.pending_codes,
                        force,
                    ) {
                        buf.pending_accounts.clear();
                        buf.pending_slots.clear();
                        buf.pending_codes.clear();
                        *buf.acct_only_count = 0;
                        *buf.deferred_count = 0;
                    } else {
                        *buf.deferred_count += 1;
                    }
                }
            } else {
                *buf.acct_only_count += 1;
                if *buf.acct_only_count >= 16
                    || buf.pending_accounts.len() >= OVERLAY_MAX_DEFERRED_SLOTS
                {
                    let force = *buf.deferred_count >= OVERLAY_MAX_DEFERRED_PUBLISHES
                        || buf.pending_accounts.len() >= OVERLAY_MAX_DEFERRED_SLOTS;
                    if buf.overlay.try_publish_iter(
                        buf.pending_accounts,
                        std::iter::empty(),
                        &[],
                        force,
                    ) {
                        buf.pending_accounts.clear();
                        *buf.acct_only_count = 0;
                        *buf.deferred_count = 0;
                    } else {
                        *buf.deferred_count += 1;
                    }
                }
            }
        }
        Ok((self.report, self.logs_bloom))
    }
}

/// Compact account state stored in [`CommittedOverlay`] for torn-free Wave-2 re-warming.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy)]
struct OverlayAccount {
    nonce: u64,
    balance: U256,
    code_hash: H256,
    has_storage: bool,
    exists: bool,
    destroyed: bool,
}

#[cfg(feature = "rayon")]
impl OverlayAccount {
    #[inline]
    fn of(account: &ethrex_levm::account::LevmAccount) -> Self {
        Self {
            nonce: account.info.nonce,
            balance: account.info.balance,
            code_hash: account.info.code_hash,
            has_storage: account.has_storage,
            exists: account.exists,
            destroyed: matches!(
                account.status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            ),
        }
    }

    #[inline]
    fn to_account_state(self) -> ethrex_common::types::AccountState {
        if !self.exists || self.destroyed {
            ethrex_common::types::AccountState::default()
        } else {
            ethrex_common::types::AccountState {
                nonce: self.nonce,
                balance: self.balance,
                storage_root: if self.has_storage {
                    H256::repeat_byte(1)
                } else {
                    *EMPTY_TRIE_HASH
                },
                code_hash: self.code_hash,
            }
        }
    }
}

/// Append-only versioned log of committed intra-block state mutations. Readers snapshot
/// `commit_id` once before re-warming a transaction, giving a consistent point-in-time view
/// without cloning maps or causing torn reads.
#[cfg(feature = "rayon")]
#[derive(Default)]
struct OverlayLog {
    commit_id: usize,
    accounts: SeededHashMap<Address, Vec<(usize, OverlayAccount)>>,
    slots: SeededHashMap<(Address, H256), Vec<(usize, U256)>>,
    codes: SeededHashMap<H256, Code>,
    /// Commit IDs at which each address's storage was cleared by destruction, kept in
    /// ascending order so point-in-time snapshots always see the latest clear `<= snap_id`.
    cleared_storage: SeededHashMap<Address, Vec<usize>>,
}

#[cfg(feature = "rayon")]
impl OverlayLog {
    #[inline]
    fn latest_account(&self, address: Address, max_cid: usize) -> Option<OverlayAccount> {
        let history = self.accounts.get(&address)?;
        for &(cid, acct) in history.iter().rev() {
            if cid <= max_cid {
                return Some(acct);
            }
        }
        None
    }

    #[inline]
    fn latest_slot(&self, address: Address, key: H256, max_cid: usize) -> Option<(usize, U256)> {
        let history = self.slots.get(&(address, key))?;
        for &(cid, val) in history.iter().rev() {
            if cid <= max_cid {
                return Some((cid, val));
            }
        }
        None
    }

    #[inline]
    fn latest_clear(&self, address: Address, max_cid: usize) -> Option<usize> {
        self.cleared_storage
            .get(&address)?
            .iter()
            .rev()
            .find(|&&cid| cid <= max_cid)
            .copied()
    }
}

/// Shared committed-state overlay published incrementally by `execute_block_pipeline` and read
/// by warmer workers so conflicting transactions are re-warmed in parallel on idle cores.
#[cfg(feature = "rayon")]
struct CommittedOverlay {
    log: std::sync::RwLock<OverlayLog>,
    commit_id: AtomicUsize,
    has_codes: AtomicBool,
    has_clears: AtomicBool,
    waiters: AtomicUsize,
    notify_lock: Mutex<()>,
    notify_cvar: Condvar,
    done: AtomicBool,
}

#[cfg(feature = "rayon")]
impl Default for CommittedOverlay {
    fn default() -> Self {
        Self {
            log: std::sync::RwLock::new(OverlayLog::default()),
            commit_id: AtomicUsize::new(0),
            has_codes: AtomicBool::new(false),
            has_clears: AtomicBool::new(false),
            waiters: AtomicUsize::new(0),
            notify_lock: Mutex::new(()),
            notify_cvar: Condvar::new(),
            done: AtomicBool::new(false),
        }
    }
}

#[cfg(feature = "rayon")]
impl CommittedOverlay {
    fn publish(
        &self,
        accounts: &[(Address, OverlayAccount)],
        slots: &[((Address, H256), U256)],
        codes: &[Code],
    ) {
        let _ = self.try_publish_iter(accounts, slots.iter().copied(), codes, true);
    }

    /// Publishes committed state into the overlay. When `block_if_contended` is `false`, uses
    /// `try_write()` so Core 0 never stalls behind Wave-1/Wave-2 reader storms; returns `true`
    /// iff the batch was committed (or was empty).
    fn try_publish_iter<I>(
        &self,
        accounts: &[(Address, OverlayAccount)],
        slots: I,
        codes: &[Code],
        block_if_contended: bool,
    ) -> bool
    where
        I: ExactSizeIterator<Item = ((Address, H256), U256)>,
    {
        let has_slots = slots.len() > 0;
        if accounts.is_empty() && !has_slots && codes.is_empty() {
            return true;
        }
        let has_slot_or_code = has_slots || !codes.is_empty();
        let mut log = if block_if_contended {
            match self.log.write() {
                Ok(guard) => guard,
                Err(_) => return true,
            }
        } else {
            match self.log.try_write() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => return false,
                Err(std::sync::TryLockError::Poisoned(_)) => return true,
            }
        };
        let cid = log.commit_id + 1;
        log.commit_id = cid;
        let mut any_clear = false;
        for &(addr, acct) in accounts {
            if acct.destroyed {
                any_clear = true;
                let clears = log.cleared_storage.entry(addr).or_default();
                if clears.last().copied() != Some(cid) {
                    clears.push(cid);
                }
            }
            let entry = log.accounts.entry(addr).or_default();
            if let Some(last) = entry.last_mut()
                && last.0 == cid
            {
                last.1 = acct;
            } else {
                entry.push((cid, acct));
            }
        }
        for (key, val) in slots {
            let entry = log.slots.entry(key).or_default();
            if let Some(last) = entry.last_mut()
                && last.0 == cid
            {
                last.1 = val;
            } else {
                entry.push((cid, val));
            }
        }
        if !codes.is_empty() {
            for code in codes {
                log.codes.entry(code.hash).or_insert_with(|| code.clone());
            }
            self.has_codes.store(true, Ordering::Release);
        }
        if any_clear {
            self.has_clears.store(true, Ordering::Release);
        }
        self.commit_id.store(cid, Ordering::Release);
        drop(log);
        // Wake sleeping Wave-2 workers only when slots/codes changed (95%+ of conflicts) and
        // at least one worker is waiting, keeping core-0 overhead near zero.
        if has_slot_or_code && self.waiters.load(Ordering::Acquire) > 0 {
            let _guard = self
                .notify_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.notify_cvar.notify_all();
        }
        true
    }

    fn finish(&self) {
        self.done.store(true, Ordering::Release);
        self.wake_waiters();
    }

    fn wake_waiters(&self) {
        let _guard = self
            .notify_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.notify_cvar.notify_all();
    }

    fn wait_for_update(&self, seen_cid: usize, should_stop: &(dyn Fn() -> bool + Sync)) {
        if self.done.load(Ordering::Acquire)
            || should_stop()
            || self.commit_id.load(Ordering::Acquire) > seen_cid
        {
            return;
        }
        self.waiters.fetch_add(1, Ordering::AcqRel);
        let guard = self
            .notify_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.done.load(Ordering::Acquire)
            && !should_stop()
            && self.commit_id.load(Ordering::Acquire) == seen_cid
        {
            let _ = self
                .notify_cvar
                .wait_timeout(guard, std::time::Duration::from_millis(1));
        }
        self.waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard that notifies sleeping Wave-2 and Tier-3 read-ahead workers when block execution
/// finishes or errors.
#[cfg(feature = "rayon")]
struct OverlayFinishGuard<'a>(&'a WarmedTxs);

#[cfg(feature = "rayon")]
impl Drop for OverlayFinishGuard<'_> {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Point-in-time view over `base` overlaid with committed intra-block state up to `snap_id`.
#[cfg(feature = "rayon")]
struct OverlayDb {
    base: Arc<dyn Database>,
    overlay: Arc<CommittedOverlay>,
    snap_id: usize,
}

#[cfg(feature = "rayon")]
impl OverlayDb {
    fn new(base: Arc<dyn Database>, overlay: Arc<CommittedOverlay>, snap_id: usize) -> Self {
        Self {
            base,
            overlay,
            snap_id,
        }
    }
}

#[cfg(feature = "rayon")]
impl Database for OverlayDb {
    fn has_synthetic_accounts(&self) -> bool {
        true
    }

    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        if let Ok(log) = self.overlay.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Ok(acct.to_account_state());
        }
        self.base.get_account_state(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<
        (
            ethrex_common::types::AccountState,
            Option<ethrex_levm::db::StorageRootHint>,
        ),
        ethrex_levm::errors::DatabaseError,
    > {
        if let Ok(log) = self.overlay.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Ok((acct.to_account_state(), None));
        }
        self.base.get_account_state_with_root_hint(address)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<ethrex_levm::db::AccountStateWithHint>, ethrex_levm::errors::DatabaseError>
    {
        addresses
            .iter()
            .map(|&addr| self.get_account_state_with_root_hint(addr))
            .collect()
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        if let Ok(log) = self.overlay.log.read() {
            let cleared = if self.overlay.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                return Ok(if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                });
            }
            if cleared.is_some() {
                return Ok(U256::zero());
            }
        }
        self.base.get_storage_value(address, key)
    }

    fn get_storage_value_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        let mut overlaid_account = false;
        if let Ok(log) = self.overlay.log.read() {
            let cleared = if self.overlay.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                return Ok(if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                });
            }
            if cleared.is_some() {
                return Ok(U256::zero());
            }
            overlaid_account = log.latest_account(address, self.snap_id).is_some();
        }
        if overlaid_account {
            return self.base.get_storage_value(address, key);
        }
        self.base
            .get_storage_value_with_root(address, key, storage_root, hashed_address)
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.base.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.base.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if self.overlay.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.overlay.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Ok(code.clone());
        }
        self.base.get_account_code(code_hash)
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH
            && self.overlay.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.overlay.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Ok(ethrex_common::types::CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        self.base.get_code_metadata(code_hash)
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        self.base.precompile_cache()
    }

    fn cached_account_state(&self, address: Address) -> Option<ethrex_common::types::AccountState> {
        if let Ok(log) = self.overlay.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Some(acct.to_account_state());
        }
        self.base.cached_account_state(address)
    }

    fn cached_account_state_with_residency(
        &self,
        address: Address,
    ) -> Option<(ethrex_common::types::AccountState, bool)> {
        if let Ok(log) = self.overlay.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Some((acct.to_account_state(), false));
        }
        self.base.cached_account_state_with_residency(address)
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        if let Ok(log) = self.overlay.log.read() {
            let cleared = if self.overlay.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                return Some(if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                });
            }
            if cleared.is_some() {
                return Some(U256::zero());
            }
        }
        self.base.cached_storage_value(address, key)
    }

    fn cached_storage_value_with_residency(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        if let Ok(log) = self.overlay.log.read() {
            let cleared = if self.overlay.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                let val = if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                };
                return Some((val, false));
            }
            if cleared.is_some() {
                return Some((U256::zero(), false));
            }
        }
        self.base.cached_storage_value_with_residency(address, key)
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        if self.overlay.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.overlay.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Some(code.clone());
        }
        self.base.cached_account_code(code_hash)
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<ethrex_common::types::CodeMetadata> {
        if code_hash != *EMPTY_KECCAK_HASH
            && self.overlay.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.overlay.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Some(ethrex_common::types::CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        self.base.cached_code_metadata(code_hash)
    }
}

/// Reads of one transaction that waited on the disk after which a read-ahead thread reads ahead
/// for it. At over [`READ_AHEAD_SLOW_READ_NANOS`] (45 µs) each, at least ~0.7 ms has been spent
/// waiting on disk by then; a transaction that reads only a few cold keys never triggers.
#[cfg(feature = "rayon")]
const READ_AHEAD_AFTER_COLD_READS: u32 = 16;

/// Most transactions of one block read ahead.
#[cfg(feature = "rayon")]
const MAX_READ_AHEAD_TXS: usize = 16;

/// Most storage slots the read-aheads of one block fetch.
#[cfg(feature = "rayon")]
const MAX_READ_AHEAD_SLOTS: usize = 8_192;

/// Most discovery rounds one Core-0 read-ahead runs.
#[cfg(feature = "rayon")]
const MAX_READ_AHEAD_ROUNDS: usize = 4;

/// Most discovery rounds one Wave-1 heavy-lane read-ahead runs.
#[cfg(feature = "rayon")]
const MAX_WAVE1_READ_AHEAD_ROUNDS: usize = 3;

/// A read-ahead round that finds fewer new keys than this ends the read-ahead: another rerun of
/// the transaction would buy little.
#[cfg(feature = "rayon")]
const READ_AHEAD_MIN_ROUND_MISSES: usize = 4;

/// Most keys of every kind the Core-0 read-aheads of one block fetch; Wave-1's read-aheads get
/// half. A storage slot, a bytecode and a bytecode length count once each; an account counts
/// twice, because fetching it also fetches its bytecode when the cache lacks that. Bounds the
/// logical reads and the memory a block's read-ahead adds, whatever mix of keys its reruns find,
/// on top of the slot budget ([`MAX_READ_AHEAD_SLOTS`]). The physical reads per key are bounded
/// separately: a key may take several reads below the cache, and a bytecode length the cache
/// lacks may read the whole bytecode. Reads a rerun makes outside discovery, such as the block
/// hashes `BLOCKHASH` looks up, are not counted here.
#[cfg(feature = "rayon")]
const MAX_READ_AHEAD_KEYS: usize = 12_288;

/// What a discovery round's second rerun answers for the storage slots the block's cache lacks
/// (see [`next_slot_answer`]). It sets the low bit of every byte, so any field packed into a
/// slot that is at least 8 bits wide reads non-zero; a narrower field reads non-zero only if it
/// covers the low bit of a byte.
#[cfg(feature = "rayon")]
const NONZERO_SLOT_ANSWER: [u8; 32] = [0x01; 32];

/// Most reruns one discovery round makes: one per answer of [`next_slot_answer`]'s ladder.
#[cfg(feature = "rayon")]
const MAX_DISCOVERY_ROUND_RERUNS: usize = 3;

/// Gas limit above which a warming unit of one transaction is discovered up front, whether or
/// not the store's reads are cold. A transaction this heavy that reads cold state reads it one
/// key after another; discovering it as warming starts fetches those keys together long before
/// execution reaches it. One with its state in memory finds nothing in its first round, which
/// costs about one run of the transaction. About one transaction a block is above this limit;
/// lighter cold transactions are left to the read-ahead execution posts when it waits on disk.
#[cfg(feature = "rayon")]
const HEAVY_UPFRONT_DISCOVERY_GAS: u64 = 10_000_000;

/// Most discovery rounds an up-front discovery of a heavy transaction runs.
#[cfg(feature = "rayon")]
const HEAVY_UPFRONT_DISCOVERY_ROUNDS: usize = 6;

/// Most reruns the up-front discoveries of one block make between them, retries included.
#[cfg(feature = "rayon")]
const HEAVY_UPFRONT_DISCOVERY_RERUNS: usize = 10;

/// Keys an up-front discovery fetches per batch. Small enough that a batch in flight when
/// execution passes the transaction ends quickly instead of holding warming open.
#[cfg(feature = "rayon")]
const UPFRONT_FETCH_CHUNK_KEYS: usize = 256;

/// How often a read-ahead for a transaction still being discovered up front checks whether that
/// discovery has ended.
#[cfg(feature = "rayon")]
const UPFRONT_WAIT_RECHECK: std::time::Duration = std::time::Duration::from_micros(200);

/// No transaction.
#[cfg(feature = "rayon")]
const NO_POSITION: usize = usize::MAX;

/// Gas the read-aheads of one block may use between them, as a multiple of the block's gas
/// limit, and at least [`MIN_READ_AHEAD_GAS`]. Kept apart from Wave-1's discovery gas so a cold
/// block cannot starve in-flight read-ahead.
#[cfg(feature = "rayon")]
const READ_AHEAD_GAS_PER_BLOCK_GAS: u64 = 1;

/// Least gas the read-aheads of a block may use, so a block with a low gas limit can still read
/// ahead for one heavy transaction.
#[cfg(feature = "rayon")]
const MIN_READ_AHEAD_GAS: u64 = 30_000_000;

/// Threads that read ahead of execution. One thread can serve a Wave-1 heavy-lane cold tx while
/// the second stays idle for immediate (`< 5 µs`) Core-0 pickup.
#[cfg(feature = "rayon")]
const READ_AHEAD_THREADS: usize = 2;

/// Longest a read-ahead thread waits without being woken before it checks whether to stop.
#[cfg(feature = "rayon")]
const READ_AHEAD_WAIT_RECHECK: std::time::Duration = std::time::Duration::from_millis(2);

#[cfg(feature = "rayon")]
static READ_AHEAD_POOL_LEASE: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "rayon")]
struct ReadAheadPoolLease;

#[cfg(feature = "rayon")]
impl Drop for ReadAheadPoolLease {
    fn drop(&mut self) {
        READ_AHEAD_POOL_LEASE.store(false, Ordering::Release);
    }
}

/// The read-ahead threads, kept for the life of the process so a block starts none.
#[cfg(feature = "rayon")]
fn read_ahead_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        match rayon::ThreadPoolBuilder::new()
            .num_threads(READ_AHEAD_THREADS)
            .thread_name(|i| format!("read-ahead-{i}"))
            .build()
        {
            Ok(pool) => Some(pool),
            Err(err) => {
                warn_contained(|| {
                    ::tracing::warn!("Failed to create the read-ahead thread pool: {err}");
                });
                None
            }
        }
    })
    .as_ref()
}

/// Acquires exclusive ownership of [`read_ahead_pool`] for one block's warming lifecycle so
/// concurrent block imports / parallel tests never stall inside `in_place_scope`.
#[cfg(feature = "rayon")]
fn try_acquire_read_ahead_pool() -> Option<(&'static rayon::ThreadPool, ReadAheadPoolLease)> {
    let pool = read_ahead_pool()?;
    if READ_AHEAD_POOL_LEASE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        Some((pool, ReadAheadPoolLease))
    } else {
        None
    }
}

/// What execution and the block warmer share to read ahead of execution. Execution runs a
/// transaction without a warmed result to take itself; when that transaction's reads keep
/// waiting on the disk, a dedicated read-ahead thread reruns it over the state execution has
/// committed so far, recording the keys it reads that the block's cache lacks, and fetches them
/// into the cache while execution reads them one at a time. Wave-1 heavy-lane workers on a warm
/// store can also post cold single-tx units to a lower-priority secondary slot (`posted_wave1`)
/// with strict Core-0 priority and >= 50% budget reservations.
#[cfg(feature = "rayon")]
pub(crate) struct ReadAhead {
    overlay: Arc<CommittedOverlay>,
    /// Position of the transaction execution is running itself, or [`NO_POSITION`].
    armed: AtomicUsize,
    /// Its reads that waited on the disk.
    armed_cold_reads: std::sync::atomic::AtomicU32,
    /// A Core-0 transaction waiting for a read-ahead thread, or [`NO_POSITION`].
    posted: AtomicUsize,
    /// Secondary slot for a Wave-1 heavy-lane warm-store transaction waiting for read-ahead.
    /// Drained only when `posted` is empty and no other Wave-1 read-ahead is already in flight.
    posted_wave1: AtomicUsize,
    /// Caps concurrent Wave-1 read-aheads to at most 1 so the second read-ahead thread always
    /// stays immediately ready for Core 0.
    wave1_in_flight: AtomicBool,
    /// The Core-0 transaction a read-ahead thread took last, and its cold reads by then.
    started_position: AtomicUsize,
    cold_reads_at_start: std::sync::atomic::AtomicU32,
    /// Transactions before this position execution has run.
    executed: AtomicUsize,
    /// Core-0 read-ahead budgets (completely independent of Wave-1 so Wave-1 reservations can
    /// never cause a Core-0 post to be refused).
    triggers_left: AtomicUsize,
    slots_left: AtomicUsize,
    keys_left: AtomicUsize,
    gas_left: AtomicU64,
    /// Separate bounded Wave-1 heavy-lane read-ahead budgets.
    wave1_triggers_left: AtomicUsize,
    wave1_slots_left: AtomicUsize,
    wave1_keys_left: AtomicUsize,
    wave1_gas_left: AtomicU64,
    /// Reruns the block's up-front discoveries may still start.
    upfront_reruns_left: AtomicUsize,
    /// Positions of the transactions being discovered up front.
    upfront_positions: Mutex<Vec<usize>>,
    /// Wakes the read-ahead threads when a transaction is posted or execution finishes.
    wake_lock: Mutex<()>,
    wake: Condvar,
    /// When the block's read-ahead state was made, and when execution last posted, in ns.
    created: std::time::Instant,
    posted_at_nanos: AtomicU64,
    stats: ReadAheadStats,
}

/// What reading ahead of execution did in one block.
#[cfg(feature = "rayon")]
#[derive(Default)]
struct ReadAheadStats {
    posted: AtomicU64,
    wave1_posted: AtomicU64,
    started: AtomicU64,
    wave1_started: AtomicU64,
    ended: AtomicU64,
    withdrawn: AtomicU64,
    pickup_nanos_max: AtomicU64,
    refused_triggers: AtomicU64,
    refused_slots: AtomicU64,
    refused_keys: AtomicU64,
    refused_gas: AtomicU64,
    gas_used: AtomicU64,
    rounds: AtomicU64,
    /// Reruns of a read-ahead round after its first (see [`next_slot_answer`]).
    retries: AtomicU64,
    /// Up-front discoveries of heavy transactions, counted apart from the read-aheads: rounds
    /// that found keys, reruns started (retries included) and the retries among them, reruns
    /// refused by the block's rerun or gas budget, keys and slots fetched, and gas charged.
    upfront_rounds: AtomicU64,
    upfront_reruns: AtomicU64,
    upfront_retries: AtomicU64,
    upfront_refused: AtomicU64,
    upfront_keys: AtomicU64,
    upfront_slots: AtomicU64,
    upfront_gas_used: AtomicU64,
    slots: AtomicU64,
    accounts: AtomicU64,
    io_nanos: AtomicU64,
    execution_cold_reads: AtomicU64,
    /// Core-0 backing-store point reads exceeding the classifier's `DISK_READ_NANOS` (120 µs)
    /// threshold, measured directly at the `Store` backend boundary (excluding in-memory caches).
    execution_disk_reads: AtomicU64,
    execution_backend_reads: AtomicU64,
    execution_store_reads: AtomicU64,
    /// Ordinary Wave-1 backing-store point reads (excluding Tier-3 read-ahead and in-memory
    /// caches), sampled for the cold-store classifier so cold stores are detected even when
    /// Wave-1 warms ahead of Core 0 and units exceed `WARM_PROBE_MAX_GAS`.
    wave1_disk_reads: AtomicU64,
    wave1_store_reads: AtomicU64,
    late_cold_reads: AtomicU64,
}

#[cfg(feature = "rayon")]
fn add_stat(counter: &AtomicU64, n: usize) {
    counter.fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// A gas budget discovery reruns are charged to: one lane of a block's read-ahead, or the block's
/// discovery gas for up-front discoveries, which also draw on the block's up-front rerun budget.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy)]
enum RerunBudget<'a> {
    Lane {
        read_ahead: &'a ReadAhead,
        is_wave1: bool,
    },
    Upfront {
        read_ahead: &'a ReadAhead,
        gas: &'a DiscoveryGas,
    },
}

#[cfg(feature = "rayon")]
impl<'a> RerunBudget<'a> {
    /// Reserves `gas_limit` for one rerun, or refuses when the budget cannot cover it.
    fn reserve(self, gas_limit: u64) -> Option<RerunCharge<'a>> {
        let reserved = match self {
            Self::Lane {
                read_ahead,
                is_wave1,
            } => {
                let bucket = if is_wave1 {
                    &read_ahead.wave1_gas_left
                } else {
                    &read_ahead.gas_left
                };
                // `AtomicU64::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
                #[allow(deprecated)]
                bucket
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                        left.checked_sub(gas_limit)
                    })
                    .is_ok()
            }
            Self::Upfront { read_ahead, gas } => {
                // `AtomicUsize::try_update` is not yet stabilized in `rust-toolchain.toml`.
                #[allow(deprecated)]
                let rerun = read_ahead
                    .upfront_reruns_left
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
                let reserved = rerun && gas.claim(gas_limit);
                if rerun && !reserved {
                    read_ahead
                        .upfront_reruns_left
                        .fetch_add(1, Ordering::AcqRel);
                }
                if reserved {
                    read_ahead
                        .stats
                        .upfront_reruns
                        .fetch_add(1, Ordering::Relaxed);
                }
                reserved
            }
        };
        // Built only once reserved: a charge dropped unsettled is charged in full.
        reserved.then(|| RerunCharge {
            budget: self,
            gas_limit,
            settled: false,
        })
    }

    fn release(self, gas_limit: u64, charged: u64) {
        match self {
            Self::Lane {
                read_ahead,
                is_wave1,
            } => read_ahead.settle_gas(is_wave1, gas_limit, charged),
            Self::Upfront { read_ahead, gas } => {
                gas.settle(gas_limit, charged);
                read_ahead
                    .stats
                    .upfront_gas_used
                    .fetch_add(charged.min(gas_limit), Ordering::Relaxed);
            }
        }
    }
}

/// A rerun's reservation of [`RerunBudget`] gas. Settled with what the rerun is charged, the rest
/// goes back; dropped unsettled, as when the rerun unwinds, the whole reservation is charged.
#[cfg(feature = "rayon")]
struct RerunCharge<'a> {
    budget: RerunBudget<'a>,
    gas_limit: u64,
    settled: bool,
}

#[cfg(feature = "rayon")]
impl RerunCharge<'_> {
    fn settle(mut self, charged: u64) {
        self.settled = true;
        self.budget.release(self.gas_limit, charged);
    }
}

#[cfg(feature = "rayon")]
impl Drop for RerunCharge<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.budget.release(self.gas_limit, self.gas_limit);
        }
    }
}

/// An up-front discovery of one transaction in progress (see [`ReadAhead::begin_upfront`]).
#[cfg(feature = "rayon")]
struct UpfrontGuard<'a> {
    read_ahead: &'a ReadAhead,
    position: usize,
}

#[cfg(feature = "rayon")]
impl Drop for UpfrontGuard<'_> {
    fn drop(&mut self) {
        let mut positions = self
            .read_ahead
            .upfront_positions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        positions.retain(|position| *position != self.position);
    }
}

/// How an up-front discovery ended.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpfrontOutcome {
    /// It ran its rounds or stopped on a budget or a low yield; the transaction's warming run
    /// follows.
    Done,
    /// Execution reached or passed the transaction, or the block ended: nothing more is run for
    /// it.
    Overtaken,
}

/// Whether an up-front discovery runs another round after its `round`th (from 0) found `found`
/// new keys, all of which the key and slot budgets granted or not. The first round's keys are
/// often the accounts and bytecodes a transaction needs before it reaches its storage, so the
/// discovery goes on whatever that round found; a later round that finds fewer than
/// [`READ_AHEAD_MIN_ROUND_MISSES`] new keys ends it.
#[cfg(feature = "rayon")]
fn upfront_round_continues(round: usize, found: usize, all_granted: bool) -> bool {
    all_granted && (round == 0 || found >= READ_AHEAD_MIN_ROUND_MISSES)
}

/// Fetches `misses` through `store` in batches of at most [`UPFRONT_FETCH_CHUNK_KEYS`] keys,
/// checking `stopped` before each, so a fetch that execution overtakes ends within one small
/// batch. The fetches do not feed the cold-store classifier. Returns `false` when `stopped` ended
/// it.
#[cfg(feature = "rayon")]
fn fetch_misses_in_chunks(
    store: &Arc<dyn Database>,
    misses: WarmMisses,
    stopped: &dyn Fn() -> bool,
) -> bool {
    let mut chunk = WarmMisses::default();
    let flush = |chunk: &mut WarmMisses| {
        if stopped() {
            return false;
        }
        fetch_misses(
            store,
            std::mem::take(chunk),
            FetchSampling::LocalOnly,
            false,
        );
        true
    };
    let WarmMisses {
        accounts,
        slots,
        codes,
        code_lengths,
    } = misses;
    for account in accounts {
        chunk.accounts.insert(account);
        if chunk.len() >= UPFRONT_FETCH_CHUNK_KEYS && !flush(&mut chunk) {
            return false;
        }
    }
    for code in codes {
        chunk.codes.insert(code);
        if chunk.len() >= UPFRONT_FETCH_CHUNK_KEYS && !flush(&mut chunk) {
            return false;
        }
    }
    for code in code_lengths {
        chunk.code_lengths.insert(code);
        if chunk.len() >= UPFRONT_FETCH_CHUNK_KEYS && !flush(&mut chunk) {
            return false;
        }
    }
    for slot in slots {
        chunk.slots.insert(slot);
        if chunk.len() >= UPFRONT_FETCH_CHUNK_KEYS && !flush(&mut chunk) {
            return false;
        }
    }
    chunk.is_empty() || flush(&mut chunk)
}

/// Panic-safe guard clearing `wave1_in_flight` and waking a peer if another Wave-1 post arrived.
#[cfg(feature = "rayon")]
struct Wave1ReadAheadGuard<'a>(&'a ReadAhead);

#[cfg(feature = "rayon")]
impl Drop for Wave1ReadAheadGuard<'_> {
    fn drop(&mut self) {
        self.0.wave1_in_flight.store(false, Ordering::Release);
        if self.0.posted_wave1.load(Ordering::Acquire) != NO_POSITION {
            self.0.wake_all();
        }
    }
}

#[cfg(feature = "rayon")]
impl ReadAhead {
    fn new(overlay: Arc<CommittedOverlay>) -> Self {
        Self {
            overlay,
            armed: AtomicUsize::new(NO_POSITION),
            armed_cold_reads: std::sync::atomic::AtomicU32::new(0),
            posted: AtomicUsize::new(NO_POSITION),
            posted_wave1: AtomicUsize::new(NO_POSITION),
            wave1_in_flight: AtomicBool::new(false),
            started_position: AtomicUsize::new(NO_POSITION),
            cold_reads_at_start: std::sync::atomic::AtomicU32::new(0),
            executed: AtomicUsize::new(0),
            triggers_left: AtomicUsize::new(MAX_READ_AHEAD_TXS),
            slots_left: AtomicUsize::new(MAX_READ_AHEAD_SLOTS),
            keys_left: AtomicUsize::new(MAX_READ_AHEAD_KEYS),
            gas_left: AtomicU64::new(0),
            wave1_triggers_left: AtomicUsize::new(MAX_READ_AHEAD_TXS / 2),
            wave1_slots_left: AtomicUsize::new(MAX_READ_AHEAD_SLOTS / 2),
            wave1_keys_left: AtomicUsize::new(MAX_READ_AHEAD_KEYS / 2),
            wave1_gas_left: AtomicU64::new(0),
            upfront_reruns_left: AtomicUsize::new(HEAVY_UPFRONT_DISCOVERY_RERUNS),
            upfront_positions: Mutex::new(Vec::new()),
            wake_lock: Mutex::new(()),
            wake: Condvar::new(),
            created: std::time::Instant::now(),
            posted_at_nanos: AtomicU64::new(0),
            stats: ReadAheadStats::default(),
        }
    }

    /// Gives Core-0 and Wave-1 read-aheads their separate bounded gas budgets:
    /// Core 0 gets `max(1x block_gas_limit, 30M)`; Wave 1 gets an independent `max(0.5x, 15M)`.
    fn set_gas(&self, block_gas_limit: u64) {
        let gas = block_gas_limit
            .saturating_mul(READ_AHEAD_GAS_PER_BLOCK_GAS)
            .max(MIN_READ_AHEAD_GAS);
        self.gas_left.store(gas, Ordering::Release);
        self.wave1_gas_left.store(gas / 2, Ordering::Release);
    }

    /// Reserves `gas_limit` from either Core-0's or Wave-1's independent read-ahead gas budget.
    #[cfg(test)]
    fn take_gas(&self, is_wave1: bool, gas_limit: u64) -> Option<RerunCharge<'_>> {
        self.lane_gas(is_wave1).reserve(gas_limit)
    }

    /// The gas budget of Core 0's or Wave 1's read-aheads.
    fn lane_gas(&self, is_wave1: bool) -> RerunBudget<'_> {
        RerunBudget::Lane {
            read_ahead: self,
            is_wave1,
        }
    }

    /// Ends a rerun that reserved `gas_limit` and consumed `used`, refunding the remainder.
    fn settle_gas(&self, is_wave1: bool, gas_limit: u64, used: u64) {
        let used = used.min(gas_limit);
        self.stats.gas_used.fetch_add(used, Ordering::Relaxed);
        let bucket = if is_wave1 {
            &self.wave1_gas_left
        } else {
            &self.gas_left
        };
        bucket.fetch_add(gas_limit - used, Ordering::Release);
    }

    fn nanos_since_created(&self) -> u64 {
        u64::try_from(self.created.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Wakes every read-ahead thread waiting for a post.
    fn wake_all(&self) {
        let _guard = self
            .wake_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.wake.notify_all();
    }

    fn has_takeable_post(&self) -> bool {
        self.posted.load(Ordering::Acquire) != NO_POSITION
            || (self.posted_wave1.load(Ordering::Acquire) != NO_POSITION
                && !self.wave1_in_flight.load(Ordering::Acquire))
    }

    /// Waits until a takeable post arrives, execution finishes, or `should_stop` returns true.
    fn wait_for_post(&self, should_stop: &(dyn Fn() -> bool + Sync)) {
        let guard = self
            .wake_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_takeable_post() || self.overlay.done.load(Ordering::Acquire) || should_stop() {
            return;
        }
        let _ = self
            .wake
            .wait_timeout(guard, READ_AHEAD_WAIT_RECHECK)
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn executed_past(&self, position: usize) -> bool {
        self.executed.load(Ordering::Acquire) > position
    }

    /// Whether Core 0 has already completed `position` or is actively executing it itself.
    /// Reads `armed` before `executed`: [`Self::disarm`] advances `executed` before it clears
    /// `armed`, so once Core 0 has armed `position` this never answers `false`.
    fn is_core0_active_or_past(&self, position: usize) -> bool {
        self.armed.load(Ordering::Acquire) == position || self.executed_past(position)
    }

    fn arm(&self, position: usize) {
        self.armed_cold_reads.store(0, Ordering::Relaxed);
        self.armed.store(position, Ordering::Release);
    }

    fn disarm(&self, position: usize) {
        self.executed
            .store(position.saturating_add(1), Ordering::Release);
        self.armed.store(NO_POSITION, Ordering::Release);
        if self
            .posted
            .compare_exchange(position, NO_POSITION, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.stats.withdrawn.fetch_add(1, Ordering::Relaxed);
            self.triggers_left.fetch_add(1, Ordering::Relaxed);
        }
        if self.started_position.load(Ordering::Acquire) == position {
            let late = self
                .armed_cold_reads
                .load(Ordering::Relaxed)
                .saturating_sub(self.cold_reads_at_start.load(Ordering::Relaxed));
            add_stat(&self.stats.late_cold_reads, late as usize);
        }
    }

    fn count_store_read(&self, cold: bool, _disk: bool, trigger_read_ahead: bool) {
        self.stats
            .execution_store_reads
            .fetch_add(1, Ordering::Relaxed);
        if cold && trigger_read_ahead {
            self.count_cold_read();
        }
    }

    fn record_execution_backend_reads(&self, disk: u64, total: u64) {
        if total > 0 {
            self.stats
                .execution_backend_reads
                .fetch_add(total, Ordering::Relaxed);
        }
        if disk > 0 {
            self.stats
                .execution_disk_reads
                .fetch_add(disk, Ordering::Relaxed);
        }
    }

    fn record_wave1_backend_reads(&self, disk: u64, total: u64) {
        if total > 0 {
            self.stats
                .wave1_store_reads
                .fetch_add(total, Ordering::Relaxed);
        }
        if disk > 0 {
            self.stats
                .wave1_disk_reads
                .fetch_add(disk, Ordering::Relaxed);
        }
    }

    fn count_cold_read(&self) {
        self.stats
            .execution_cold_reads
            .fetch_add(1, Ordering::Relaxed);
        let position = self.armed.load(Ordering::Relaxed);
        if position == NO_POSITION {
            return;
        }
        let reads = self.armed_cold_reads.fetch_add(1, Ordering::Relaxed) + 1;
        if reads != READ_AHEAD_AFTER_COLD_READS {
            return;
        }
        // `AtomicUsize::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
        #[allow(deprecated)]
        let admitted = self
            .triggers_left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if !admitted {
            self.stats.refused_triggers.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.stats.posted.fetch_add(1, Ordering::Relaxed);
        self.posted_at_nanos
            .store(self.nanos_since_created(), Ordering::Relaxed);
        self.posted.store(position, Ordering::Release);
        self.wake_all();
    }

    /// Posts a warm-store heavy Wave-1 transaction to the secondary read-ahead slot without
    /// clobbering Core 0's `posted` slot or drawing on Core 0's budgets.
    fn post_wave1(&self, position: usize) {
        if self.overlay.done.load(Ordering::Acquire)
            || self.is_core0_active_or_past(position)
            || self.posted_wave1.load(Ordering::Acquire) != NO_POSITION
        {
            return;
        }
        // `AtomicUsize::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
        #[allow(deprecated)]
        let admitted = self
            .wave1_triggers_left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if !admitted {
            return;
        }
        if self
            .posted_wave1
            .compare_exchange(NO_POSITION, position, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            self.wave1_triggers_left.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.stats.wave1_posted.fetch_add(1, Ordering::Relaxed);
        self.wake_all();
    }

    /// Takes the next posted transaction, strictly prioritizing Core 0's `posted` slot over
    /// Wave 1's secondary slot. Returns `(position, Option<Wave1ReadAheadGuard>)`.
    fn take_posted(&self) -> Option<(usize, Option<Wave1ReadAheadGuard<'_>>)> {
        if self.posted.load(Ordering::Acquire) != NO_POSITION {
            let position = self.posted.swap(NO_POSITION, Ordering::AcqRel);
            if position != NO_POSITION {
                self.cold_reads_at_start.store(
                    self.armed_cold_reads.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                self.started_position.store(position, Ordering::Release);
                let waited = self
                    .nanos_since_created()
                    .saturating_sub(self.posted_at_nanos.load(Ordering::Relaxed));
                self.stats
                    .pickup_nanos_max
                    .fetch_max(waited, Ordering::Relaxed);
                self.stats.started.fetch_add(1, Ordering::Relaxed);
                return Some((position, None));
            }
        }
        if self.posted_wave1.load(Ordering::Acquire) == NO_POSITION {
            return None;
        }
        if self
            .wave1_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        let guard = Wave1ReadAheadGuard(self);
        let position = self.posted_wave1.swap(NO_POSITION, Ordering::AcqRel);
        if position == NO_POSITION {
            drop(guard);
            return None;
        }
        // Recheck against active Core-0 execution so a Wave-1 post for a tx Core 0 is already
        // executing or has finished does not duplicate Core-0 read-ahead work.
        if self.is_core0_active_or_past(position) {
            self.wave1_triggers_left.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return None;
        }
        self.stats.wave1_started.fetch_add(1, Ordering::Relaxed);
        Some((position, Some(guard)))
    }

    /// Claims up to `wanted` slots from either Core-0's or Wave-1's independent slot budget.
    fn claim_slots(&self, is_wave1: bool, wanted: usize) -> usize {
        let bucket = if is_wave1 {
            &self.wave1_slots_left
        } else {
            &self.slots_left
        };
        // `AtomicUsize::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
        #[allow(deprecated)]
        let (Ok(left) | Err(left)) =
            bucket.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(wanted))
            });
        left.min(wanted)
    }

    /// Claims up to `wanted` keys of any kind from either Core-0's or Wave-1's key budget.
    fn claim_keys(&self, is_wave1: bool, wanted: usize) -> usize {
        let bucket = if is_wave1 {
            &self.wave1_keys_left
        } else {
            &self.keys_left
        };
        // `AtomicUsize::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
        #[allow(deprecated)]
        let (Ok(left) | Err(left)) =
            bucket.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(wanted))
            });
        left.min(wanted)
    }

    /// Marks `position` as discovered up front for as long as the returned guard lives, so a
    /// read-ahead for it waits for that discovery instead of running a second one beside it.
    /// Refuses when execution already runs the transaction, has run past it, or has posted it.
    /// The checks run under the registry's lock: when a read-ahead takes the transaction before
    /// them, the discovery is refused; when it takes it after, it finds the registration and
    /// waits.
    fn begin_upfront(&self, position: usize) -> Option<UpfrontGuard<'_>> {
        let mut positions = self.upfront_positions.lock().ok()?;
        if self.is_core0_active_or_past(position)
            || self.posted.load(Ordering::Acquire) == position
            || self.started_position.load(Ordering::Acquire) == position
        {
            return None;
        }
        positions.push(position);
        drop(positions);
        Some(UpfrontGuard {
            read_ahead: self,
            position,
        })
    }

    /// Whether the transaction at `position` is being discovered up front.
    fn upfront_running(&self, position: usize) -> bool {
        self.upfront_positions
            .lock()
            .is_ok_and(|positions| positions.contains(&position))
    }

    /// Keys the lane may still fetch.
    fn keys_left(&self, is_wave1: bool) -> usize {
        if is_wave1 {
            self.wave1_keys_left.load(Ordering::Relaxed)
        } else {
            self.keys_left.load(Ordering::Relaxed)
        }
    }

    /// Keeps the part of a round's `misses` the lane's slot and key budgets grant, counting a
    /// refusal for each budget that fell short, and returns it with whether all were granted.
    /// Slots are claimed first. An account is charged two keys, itself and the bytecode
    /// [`fetch_misses`] reads for it when the cache lacks that. When the key budget falls short,
    /// accounts and bytecodes are kept before slots, and what is dropped goes back to the budgets.
    fn grant(&self, is_wave1: bool, mut misses: WarmMisses) -> (WarmMisses, bool) {
        let wanted_slots = misses.slots.len();
        let granted_slots = self.claim_slots(is_wave1, wanted_slots);
        if granted_slots < wanted_slots {
            self.stats.refused_slots.fetch_add(1, Ordering::Relaxed);
            misses.slots = misses.slots.into_iter().take(granted_slots).collect();
        }
        let wanted_keys = misses.charged_keys();
        let granted_keys = self.claim_keys(is_wave1, wanted_keys);
        if granted_keys < wanted_keys {
            self.stats.refused_keys.fetch_add(1, Ordering::Relaxed);
            let slots_before = misses.slots.len();
            misses.keep_first(granted_keys);
            let dropped_slots = slots_before - misses.slots.len();
            let (slot_bucket, key_bucket) = if is_wave1 {
                (&self.wave1_slots_left, &self.wave1_keys_left)
            } else {
                (&self.slots_left, &self.keys_left)
            };
            slot_bucket.fetch_add(dropped_slots, Ordering::Relaxed);
            key_bucket.fetch_add(granted_keys - misses.charged_keys(), Ordering::Relaxed);
        }
        let all_granted = granted_slots == wanted_slots && granted_keys == wanted_keys;
        (misses, all_granted)
    }

    /// Runs one discovery round for a transaction with `gas_limit`: `rerun` runs the
    /// transaction over the view it is given, which answers what the block's cache lacks instead
    /// of reading it, and returns its report. The keys found are charged to the `is_wave1` lane's
    /// key budget by [`Self::grant`]; each rerun is charged to `gas` the gas it metered before
    /// refunds ([`rerun_gas_used`]). Returns the keys found, or `None` when the lane's key
    /// budget is spent, `gas` refused the round's first rerun, or `stopped` held after a rerun.
    ///
    /// A missing slot reads first as 1, so a check that a stored value exists, is positive or
    /// lies in the past passes and the rerun goes on to the reads behind it; a zero would end it
    /// at the first such check, one key per round. When that rerun fails after missing a slot,
    /// the round reruns the transaction with the next answer of [`next_slot_answer`]'s ladder, at
    /// most [`MAX_DISCOVERY_ROUND_RERUNS`] reruns in all, and keeps the keys every rerun found.
    /// The answers stay in each rerun's own state: a view stops using the block's precompile
    /// cache once it has answered a slot with a non-zero value, only the keys found leave it, and
    /// their values are then read from the store.
    ///
    /// The round checks `stopped` (execution passed the transaction, or the block ended) before
    /// each rerun and ends without starting one once it holds. A rerun that finished is charged
    /// the gas it metered even when execution passed the transaction meanwhile, and its keys are
    /// then dropped; one cut short without a report, or that unwinds, is charged its whole
    /// reservation.
    fn discovery_round(
        &self,
        is_wave1: bool,
        gas: RerunBudget<'_>,
        gas_limit: u64,
        view_base: &dyn Fn() -> Arc<dyn Database>,
        rerun: &mut dyn FnMut(Arc<DiscoveryDb>) -> RerunReport,
        stopped: &dyn Fn() -> bool,
    ) -> Option<WarmMisses> {
        if self.keys_left(is_wave1) == 0 {
            self.stats.refused_keys.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let upfront = matches!(gas, RerunBudget::Upfront { .. });
        let mut misses = WarmMisses::default();
        let mut answer = U256::one();
        for rerun_index in 0..MAX_DISCOVERY_ROUND_RERUNS {
            if stopped() {
                return None;
            }
            let Some(charge) = gas.reserve(gas_limit) else {
                let refused = if upfront {
                    &self.stats.upfront_refused
                } else {
                    &self.stats.refused_gas
                };
                refused.fetch_add(1, Ordering::Relaxed);
                return (rerun_index > 0).then_some(misses);
            };
            if rerun_index > 0 {
                let retries = if upfront {
                    &self.stats.upfront_retries
                } else {
                    &self.stats.retries
                };
                retries.fetch_add(1, Ordering::Relaxed);
            }
            let view = Arc::new(DiscoveryDb::answering_missing_slots(view_base(), answer));
            let report = rerun(view.clone());
            charge.settle(rerun_gas_used(&report, gas_limit));
            if stopped() {
                return None;
            }
            let found = view.take_misses();
            let missed_slot = !found.slots.is_empty();
            misses.extend(found);
            match next_slot_answer(answer, &report) {
                Some(next) if missed_slot => answer = next,
                _ => break,
            }
        }
        Some(misses)
    }

    fn summary(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let stats = &self.stats;
        format!(
            "tier3_posted={} tier3_wave1_posted={} tier3_inflight_started={} \
             tier3_wave1_started={} tier3_pickup_us={:.1} tier3_withdrawn={} \
             tier3_refused_triggers={} tier3_refused_slots={} tier3_refused_keys={} \
             tier3_refused_gas={} tier3_rounds={} tier3_retries={} tier3_discovered_slots={} \
             tier3_discovered_accounts={} tier3_io_ms={:.2} tier3_late_cold_reads={} \
             execution_cold_reads={} execution_store_reads={} tier3_gas_used={} \
             tier3_upfront_rounds={} tier3_upfront_reruns={} tier3_upfront_retries={} \
             tier3_upfront_refused={} tier3_upfront_keys={} tier3_upfront_slots={} \
             tier3_upfront_gas_used={}",
            load(&stats.posted),
            load(&stats.wave1_posted),
            load(&stats.started),
            load(&stats.wave1_started),
            load(&stats.pickup_nanos_max) as f64 / 1000.0,
            load(&stats.withdrawn),
            load(&stats.refused_triggers),
            load(&stats.refused_slots),
            load(&stats.refused_keys),
            load(&stats.refused_gas),
            load(&stats.rounds),
            load(&stats.retries),
            load(&stats.slots),
            load(&stats.accounts),
            std::time::Duration::from_nanos(load(&stats.io_nanos)).as_secs_f64() * 1000.0,
            load(&stats.late_cold_reads),
            load(&stats.execution_cold_reads),
            load(&stats.execution_store_reads),
            load(&stats.gas_used),
            load(&stats.upfront_rounds),
            load(&stats.upfront_reruns),
            load(&stats.upfront_retries),
            load(&stats.upfront_refused),
            load(&stats.upfront_keys),
            load(&stats.upfront_slots),
            load(&stats.upfront_gas_used),
        )
    }
}

#[cfg(feature = "rayon")]
enum ReadAheadWatcher {
    Execution {
        read_ahead: Arc<ReadAhead>,
        trigger_read_ahead: bool,
    },
    Wave1 {
        read_ahead: Arc<ReadAhead>,
        trigger_position: Option<usize>,
        slow_reads: std::cell::Cell<u32>,
        posted: std::cell::Cell<bool>,
    },
}

#[cfg(feature = "rayon")]
thread_local! {
    /// Active read-ahead watch on this thread (Core 0 execution or a Wave-1 heavy-lane worker).
    static EXECUTION_READ_AHEAD: std::cell::RefCell<Option<ReadAheadWatcher>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `read`, a read that missed the block's cache and went to the store beneath it, and
/// counts it for reading ahead when it waited on the disk on a watched thread (Core 0 execution
/// or a warm-store Wave-1 heavy-lane worker). On every other thread it costs one TLS check.
#[cfg(feature = "rayon")]
pub(crate) fn timed_store_read<T>(read: impl FnOnce() -> T) -> T {
    if !EXECUTION_READ_AHEAD.with_borrow(Option::is_some) {
        return read();
    }
    let start = std::time::Instant::now();
    let value = read();
    let elapsed_nanos = start.elapsed().as_nanos();
    let cold = elapsed_nanos > READ_AHEAD_SLOW_READ_NANOS;
    let disk = elapsed_nanos > DISK_READ_NANOS;
    EXECUTION_READ_AHEAD.with_borrow(|watcher| match watcher {
        Some(ReadAheadWatcher::Execution {
            read_ahead,
            trigger_read_ahead,
        }) => {
            read_ahead.count_store_read(cold, disk, *trigger_read_ahead);
        }
        Some(ReadAheadWatcher::Wave1 {
            read_ahead,
            trigger_position,
            slow_reads,
            posted,
        }) => {
            if let Some(position) = *trigger_position
                && cold
                && !posted.get()
            {
                let n = slow_reads.get().saturating_add(1);
                slow_reads.set(n);
                if n == READ_AHEAD_AFTER_COLD_READS {
                    posted.set(true);
                    read_ahead.post_wave1(position);
                }
            }
        }
        None => {}
    });
    value
}

#[cfg(feature = "rayon")]
enum BackendReadTarget {
    Execution(Arc<ReadAhead>),
    Wave1(Arc<ReadAhead>),
}

/// Counts this thread's slow store reads for a block's read-ahead and records true
/// backing-store point reads (measured at `Store`'s backend boundary) for the classifier.
#[cfg(feature = "rayon")]
struct ReadAheadWatch {
    backend_scope: ethrex_common::utils::backend_read_metrics::Scope,
    target: BackendReadTarget,
    has_tls_watcher: bool,
}

#[cfg(feature = "rayon")]
impl ReadAheadWatch {
    fn start(results: &WarmedTxs, trigger_read_ahead: bool) -> Self {
        let read_ahead = results.read_ahead.clone();
        EXECUTION_READ_AHEAD.with_borrow_mut(|watched| {
            *watched = Some(ReadAheadWatcher::Execution {
                read_ahead: read_ahead.clone(),
                trigger_read_ahead,
            });
        });
        Self {
            backend_scope: ethrex_common::utils::backend_read_metrics::Scope::enter(),
            target: BackendReadTarget::Execution(read_ahead),
            has_tls_watcher: true,
        }
    }

    fn start_wave1(results: &WarmedTxs, trigger_position: Option<usize>) -> Self {
        let read_ahead = results.read_ahead.clone();
        let has_tls_watcher = trigger_position.is_some();
        if has_tls_watcher {
            EXECUTION_READ_AHEAD.with_borrow_mut(|watched| {
                *watched = Some(ReadAheadWatcher::Wave1 {
                    read_ahead: read_ahead.clone(),
                    trigger_position,
                    slow_reads: std::cell::Cell::new(0),
                    posted: std::cell::Cell::new(false),
                });
            });
        }
        Self {
            backend_scope: ethrex_common::utils::backend_read_metrics::Scope::enter(),
            target: BackendReadTarget::Wave1(read_ahead),
            has_tls_watcher,
        }
    }
}

#[cfg(feature = "rayon")]
impl Drop for ReadAheadWatch {
    fn drop(&mut self) {
        let (disk, total) = self.backend_scope.take();
        match &self.target {
            BackendReadTarget::Execution(ra) => ra.record_execution_backend_reads(disk, total),
            BackendReadTarget::Wave1(ra) => ra.record_wave1_backend_reads(disk, total),
        }
        if self.has_tls_watcher {
            let _ = EXECUTION_READ_AHEAD.try_with(|watched| *watched.borrow_mut() = None);
        }
    }
}

/// The store as the block warmer reads it while execution may still take its results. Every read
/// first checks whether execution is done with the block (or past `until_executed`, or has
/// reached it when `stop_once_reached`) and is refused once it is, so an in-flight warming run or
/// fetch stops promptly without blocking `warm_handle.join()`. Reads of what is already in memory
/// are not refused.
#[cfg(feature = "rayon")]
struct WarmingStore {
    inner: Arc<dyn Database>,
    overlay: Option<Arc<CommittedOverlay>>,
    cancelled: Option<Arc<AtomicBool>>,
    until_executed: Option<(Arc<ReadAhead>, usize)>,
    stop_once_reached: bool,
}

#[cfg(feature = "rayon")]
impl WarmingStore {
    fn wrap(store: Arc<dyn Database>, results: Option<&WarmedTxs>) -> Arc<dyn Database> {
        Self::wrap_with_cancel(store, results, None)
    }

    fn wrap_with_cancel(
        store: Arc<dyn Database>,
        results: Option<&WarmedTxs>,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Arc<dyn Database> {
        if results.is_none() && cancelled.is_none() {
            return store;
        }
        Arc::new(Self {
            inner: store,
            overlay: results.map(|results| results.overlay.clone()),
            cancelled,
            until_executed: None,
            stop_once_reached: false,
        })
    }

    fn until_executed(
        store: Arc<dyn Database>,
        results: &WarmedTxs,
        position: usize,
    ) -> Arc<dyn Database> {
        Arc::new(Self {
            inner: store,
            overlay: Some(results.overlay.clone()),
            cancelled: None,
            until_executed: Some((results.read_ahead.clone(), position)),
            stop_once_reached: false,
        })
    }

    /// [`Self::until_executed`] for a warming run that is of no use once execution runs the
    /// transaction at `position` itself: `None` when execution has already reached it, else a
    /// store whose reads are refused from the moment it does.
    fn until_reached(
        store: Arc<dyn Database>,
        results: &WarmedTxs,
        position: usize,
    ) -> Option<Arc<dyn Database>> {
        if results.read_ahead.is_core0_active_or_past(position) {
            return None;
        }
        Some(Arc::new(Self {
            inner: store,
            overlay: Some(results.overlay.clone()),
            cancelled: None,
            until_executed: Some((results.read_ahead.clone(), position)),
            stop_once_reached: true,
        }))
    }

    fn check(&self) -> Result<(), ethrex_levm::errors::DatabaseError> {
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            || self
                .overlay
                .as_ref()
                .is_some_and(|overlay| overlay.done.load(Ordering::Acquire))
        {
            return Err(ethrex_levm::errors::DatabaseError::Custom(
                "block execution finished: warming stopped".to_string(),
            ));
        }
        if let Some((read_ahead, position)) = &self.until_executed
            && (read_ahead.executed_past(*position)
                || (self.stop_once_reached && read_ahead.is_core0_active_or_past(*position)))
        {
            return Err(ethrex_levm::errors::DatabaseError::Custom(
                "transaction executed: read-ahead stopped".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "rayon")]
impl Database for WarmingStore {
    fn has_synthetic_accounts(&self) -> bool {
        self.inner.has_synthetic_accounts()
    }

    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_account_state(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<
        (
            ethrex_common::types::AccountState,
            Option<ethrex_levm::db::StorageRootHint>,
        ),
        ethrex_levm::errors::DatabaseError,
    > {
        self.check()?;
        self.inner.get_account_state_with_root_hint(address)
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_storage_value(address, key)
    }

    fn get_storage_value_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner
            .get_storage_value_with_root(address, key, storage_root, hashed_address)
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.inner.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_account_code(code_hash)
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_code_metadata(code_hash)
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        self.inner.precompile_cache()
    }

    fn cached_account_state(&self, address: Address) -> Option<ethrex_common::types::AccountState> {
        self.inner.cached_account_state(address)
    }

    fn cached_account_state_with_residency(
        &self,
        address: Address,
    ) -> Option<(ethrex_common::types::AccountState, bool)> {
        self.inner.cached_account_state_with_residency(address)
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        self.inner.cached_storage_value(address, key)
    }

    fn cached_storage_value_with_residency(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        self.inner.cached_storage_value_with_residency(address, key)
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        self.inner.cached_account_code(code_hash)
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<ethrex_common::types::CodeMetadata> {
        self.inner.cached_code_metadata(code_hash)
    }

    fn record_block_writes(&self, updates: &[AccountUpdate]) {
        self.inner.record_block_writes(updates);
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.inner.peek_account_code(code_hash)
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<ethrex_common::types::AccountState>, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_account_states_batch(addresses)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<ethrex_levm::db::AccountStateWithHint>, ethrex_levm::errors::DatabaseError>
    {
        self.check()?;
        self.inner
            .get_account_states_batch_with_root_hints(addresses)
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<ethrex_levm::db::AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        ethrex_levm::errors::DatabaseError,
    > {
        self.check()?;
        self.inner
            .get_account_states_batch_counted_with_root_hints(addresses)
    }

    fn get_account_codes_batch(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Code>>, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_account_codes_batch(code_hashes)
    }

    fn get_storage_values_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<U256>, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.get_storage_values_batch(keys)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.inner.code_cache_budget_bytes()
    }

    fn prefetch_codes(
        &self,
        code_hashes: &[H256],
    ) -> Result<u64, ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.prefetch_codes(code_hashes)
    }

    fn prefetch_accounts(
        &self,
        addresses: &[Address],
    ) -> Result<(), ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.prefetch_accounts(addresses)
    }

    fn prefetch_storage(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<(), ethrex_levm::errors::DatabaseError> {
        self.check()?;
        self.inner.prefetch_storage(keys)
    }

    fn has_resident_account(&self, address: Address) -> bool {
        self.inner.has_resident_account(address)
    }

    fn has_resident_storage(&self, address: Address, key: H256) -> bool {
        self.inner.has_resident_storage(address, key)
    }

    fn has_resident_code(&self, code_hash: H256) -> bool {
        self.inner.has_resident_code(code_hash)
    }

    fn prefetch_codes_batched(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
    ) -> Result<
        (
            u64,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        ethrex_levm::errors::DatabaseError,
    > {
        self.check()?;
        self.inner.prefetch_codes_batched(code_hashes, measure_io)
    }

    fn prefetch_accounts_batched(
        &self,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        ethrex_levm::errors::DatabaseError,
    > {
        self.check()?;
        self.inner.prefetch_accounts_batched(addresses, measure_io)
    }

    fn prefetch_storage_batched(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<
        ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ethrex_levm::errors::DatabaseError,
    > {
        self.check()?;
        self.inner.prefetch_storage_batched(keys, measure_io)
    }
}

/// The coinbase's balance, read without recording it as the transaction's read.
#[cfg(feature = "rayon")]
fn coinbase_balance(
    db: &mut GeneralizedDatabase,
    coinbase: Address,
) -> Result<U256, InternalError> {
    let paused = std::mem::replace(&mut db.reads_paused, true);
    let balance = db.get_account(coinbase).map(|account| account.info.balance);
    db.reads_paused = paused;
    balance
}

#[derive(Default)]
struct WarmedSlot {
    tx: Option<WarmedTx>,
    in_flight: bool,
    in_flight_started: Option<std::time::Instant>,
    #[cfg(feature = "rayon")]
    generation: u32,
    #[cfg(feature = "rayon")]
    checked_cid: usize,
    #[cfg(feature = "rayon")]
    rewarm_count: u8,
    /// Set for 2nd+ transactions of a split heavy-sender group that Wave 1 ran unchecked
    /// against parent state without publishing, so Wave 2 can warm them on the live overlay
    /// once their sender's committed nonce matches `tx.nonce()`.
    #[cfg(feature = "rayon")]
    needs_overlay_warm: bool,
}

#[derive(Default)]
struct BlockTxSlot {
    tx_hash: std::sync::OnceLock<H256>,
    /// Coordinated single-flight sender cell memoizing the deterministic recovery result
    /// (`Ok(addr)` or `Err(CryptoError)`) so neither valid senders nor invalid signatures repeat
    /// ECDSA or canonical hashing across warmer and executor threads.
    tx_sender: std::sync::OnceLock<Result<Address, ethrex_crypto::CryptoError>>,
}

enum BlockTxSource {
    Block(Arc<Block>),
    Sealed(Arc<ethrex_common::types::SealedBlock>),
    Decoded(Arc<ethrex_common::types::DecodedBlock>),
}

impl BlockTxSource {
    #[inline]
    fn header(&self) -> &BlockHeader {
        match self {
            Self::Block(block) => &block.header,
            Self::Sealed(sealed) => &sealed.block().header,
            Self::Decoded(decoded) => &decoded.block().header,
        }
    }

    #[inline]
    fn transactions(&self) -> &[Transaction] {
        match self {
            Self::Block(block) => block.body.transactions.as_slice(),
            Self::Sealed(sealed) => sealed.block().body.transactions.as_slice(),
            Self::Decoded(decoded) => decoded.block().body.transactions.as_slice(),
        }
    }

    #[inline]
    fn decoded(&self) -> Option<&ethrex_common::types::DecodedBlock> {
        match self {
            Self::Decoded(decoded) => Some(decoded),
            Self::Block(_) | Self::Sealed(_) => None,
        }
    }

    #[inline]
    fn sealed(&self) -> Option<&ethrex_common::types::SealedBlock> {
        match self {
            Self::Sealed(sealed) => Some(sealed),
            Self::Block(_) | Self::Decoded(_) => None,
        }
    }
}

/// Block-scoped immutable transaction hash and sender cache permanently bound by slice pointer
/// identity to an immutable `Arc`-owned [`Block`], [`ethrex_common::types::SealedBlock`], or
/// [`ethrex_common::types::DecodedBlock`]. Shared across prewarm seeding, parallel sender
/// recovery, warming, and sequential/BAL/witness/non-Rayon execution so over-cap and frame
/// transactions never re-encode or duplicate ECDSA recovery, while refusing every slot read/write
/// for any mismatched slice.
pub struct BlockTxCache {
    source: BlockTxSource,
    slots: Box<[BlockTxSlot]>,
}

impl BlockTxCache {
    pub fn for_block(block: Arc<Block>) -> Self {
        let transactions = block.body.transactions.len();
        Self {
            source: BlockTxSource::Block(block),
            slots: (0..transactions).map(|_| BlockTxSlot::default()).collect(),
        }
    }

    pub fn for_sealed_block(sealed: Arc<ethrex_common::types::SealedBlock>) -> Self {
        let transactions = sealed.block().body.transactions.len();
        Self {
            source: BlockTxSource::Sealed(sealed),
            slots: (0..transactions).map(|_| BlockTxSlot::default()).collect(),
        }
    }

    pub fn for_decoded_block(decoded: Arc<ethrex_common::types::DecodedBlock>) -> Self {
        let transactions = decoded.block().body.transactions.len();
        Self {
            source: BlockTxSource::Decoded(decoded),
            slots: (0..transactions).map(|_| BlockTxSlot::default()).collect(),
        }
    }

    #[inline]
    fn matches_bound_slice(&self, txs: &[Transaction]) -> bool {
        let bound = self.source.transactions();
        std::ptr::eq(bound.as_ptr(), txs.as_ptr()) && bound.len() == txs.len()
    }

    #[inline]
    fn matches_bound_header_and_txs(&self, header: &BlockHeader, txs: &[Transaction]) -> bool {
        std::ptr::eq(self.source.header(), header) && self.matches_bound_slice(txs)
    }

    #[inline]
    fn bound_decoded(&self, txs: &[Transaction]) -> Option<&ethrex_common::types::DecodedBlock> {
        self.matches_bound_slice(txs)
            .then(|| self.source.decoded())
            .flatten()
    }

    #[inline]
    fn bound_sealed(&self, txs: &[Transaction]) -> Option<&ethrex_common::types::SealedBlock> {
        self.matches_bound_slice(txs)
            .then(|| self.source.sealed())
            .flatten()
    }

    #[cfg(feature = "rayon")]
    fn cached_sender_at(&self, txs: &[Transaction], pos: usize) -> Option<Address> {
        if !self.matches_bound_slice(txs) {
            return None;
        }
        self.slots.get(pos)?.tx_sender.get()?.as_ref().ok().copied()
    }

    #[cfg(feature = "rayon")]
    fn set_cached_sender_at(&self, txs: &[Transaction], pos: usize, sender: Address) {
        if !self.matches_bound_slice(txs) {
            return;
        }
        if let Some(slot) = self.slots.get(pos) {
            let _ = slot.tx_sender.set(Ok(sender));
        }
    }

    pub fn tx_hash_at(&self, txs: &[Transaction], pos: usize, crypto: &dyn Crypto) -> H256 {
        let tx = &txs[pos];
        if !Transaction::crypto_allows_tx_cache(crypto) || !self.matches_bound_slice(txs) {
            return tx.verified_canonical_hash(crypto);
        }
        if let Some(decoded) = self.bound_decoded(txs)
            && let Some(hash) = decoded.sealed_tx_hash_at(pos, crypto)
        {
            return hash;
        }
        if let Some(sealed) = self.bound_sealed(txs)
            && let Some(hash) = sealed.tx_hash_at(pos, crypto)
        {
            return hash;
        }
        if let Some(slot) = self.slots.get(pos) {
            return *slot
                .tx_hash
                .get_or_init(|| tx.verified_canonical_hash(crypto));
        }
        tx.verified_canonical_hash(crypto)
    }

    #[cfg(feature = "rayon")]
    fn tx_hash_at_bound(&self, pos: usize, crypto: &dyn Crypto) -> Option<H256> {
        let txs = self.source.transactions();
        (pos < txs.len()).then(|| self.tx_hash_at(txs, pos, crypto))
    }

    #[cfg(feature = "rayon")]
    fn probe_global_signer_cache_at(
        &self,
        txs: &[Transaction],
        pos: usize,
        crypto: &dyn Crypto,
    ) -> Option<Address> {
        let tx = &txs[pos];
        if !self.matches_bound_slice(txs) || !Transaction::crypto_allows_tx_cache(crypto) {
            return None;
        }
        if let Some(sender) = self
            .cached_sender_at(txs, pos)
            .or_else(|| tx.sealed_sender_cache())
        {
            self.set_cached_sender_at(txs, pos, sender);
            return Some(sender);
        }
        if let Some(decoded) = self.bound_decoded(txs) {
            let sender = decoded.probe_global_signer_cache_at(pos, crypto)?;
            self.set_cached_sender_at(txs, pos, sender);
            return Some(sender);
        }
        if let Some(sealed) = self.bound_sealed(txs) {
            let sender = sealed.probe_global_signer_cache_at(pos, crypto)?;
            self.set_cached_sender_at(txs, pos, sender);
            return Some(sender);
        }
        let (verified_hash, sender) = tx.probe_global_signer_cache_no_public_cache(crypto);
        if let Some(slot) = self.slots.get(pos) {
            let _ = slot.tx_hash.set(verified_hash);
            if let Some(addr) = sender {
                let _ = slot.tx_sender.set(Ok(addr));
            }
        }
        sender
    }

    /// Resolves transaction `pos`'s sender with single-flight coordination across warmer and
    /// executor threads, reusing and populating `GLOBAL_SIGNER_CACHE` via the sealed
    /// `DecodedBlock` / `SealedBlock` hash when bound so over-cap transactions never re-encode or
    /// duplicate ECDSA, and memoizing both valid senders and signature failures without consulting
    /// caller-writable public `sender_cache` cells.
    pub fn tx_sender_at(
        &self,
        txs: &[Transaction],
        pos: usize,
        crypto: &dyn Crypto,
    ) -> Result<Address, ethrex_crypto::CryptoError> {
        let tx = &txs[pos];
        if !Transaction::crypto_allows_tx_cache(crypto) || !self.matches_bound_slice(txs) {
            return tx.recover_sender_no_public_cache(crypto).map(|(s, _)| s);
        }
        let Some(slot) = self.slots.get(pos) else {
            return tx.recover_sender_no_public_cache(crypto).map(|(s, _)| s);
        };
        if let Some(res) = slot.tx_sender.get() {
            return res.clone();
        }
        if let Some(addr) = tx.sealed_sender_cache() {
            let _ = slot.tx_sender.set(Ok(addr));
            return Ok(addr);
        }
        slot.tx_sender
            .get_or_init(|| {
                if let Some(decoded) = self.bound_decoded(txs)
                    && let Some(r) = decoded.recover_sender_at(pos, crypto)
                {
                    r
                } else if let Some(sealed) = self.bound_sealed(txs)
                    && let Some(r) = sealed.recover_sender_at(pos, crypto)
                {
                    r
                } else {
                    tx.recover_sender_no_public_cache(crypto)
                        .map(|(s, maybe_hash)| {
                            if let Some(h) = maybe_hash {
                                let _ = slot.tx_hash.set(h);
                            }
                            s
                        })
                }
            })
            .clone()
    }

    /// Recovers all transaction senders for `txs` (in parallel when `rayon` is enabled) using
    /// this block-scoped cache so witness and BAL paths also reuse sealed decode-time hints.
    pub fn recover_all_senders<'a>(
        &self,
        txs: &'a [Transaction],
        crypto: &dyn Crypto,
    ) -> Result<Vec<(&'a Transaction, Address)>, EvmError> {
        #[cfg(feature = "rayon")]
        {
            recover_tx_slice_senders_with_cache(
                txs,
                0..txs.len(),
                Some(self),
                crypto,
                false,
                &|| false,
            )
            .map(|opt| opt.unwrap_or_default())
        }
        #[cfg(not(feature = "rayon"))]
        {
            txs.iter()
                .enumerate()
                .map(|(pos, tx)| {
                    self.tx_sender_at(txs, pos, crypto)
                        .map(|sender| (tx, sender))
                        .map_err(|error| {
                            EvmError::Transaction(format!(
                                "Couldn't recover addresses with error: {error}"
                            ))
                        })
                })
                .collect()
        }
    }
}

#[derive(Default)]
struct WarmedSlotEntry {
    slot: Mutex<WarmedSlot>,
    cvar: Condvar,
    #[cfg(feature = "rayon")]
    checked_cid: AtomicUsize,
    #[cfg(feature = "rayon")]
    ready_for_wave2: AtomicBool,
    #[cfg(feature = "rayon")]
    in_flight: AtomicBool,
    #[cfg(test)]
    waiters: AtomicUsize,
}

/// Panic-safe generation-guarded lease that marks a transaction slot `in_flight` while a warmer
/// worker executes it, waking execution once the result is published or aborted. Comparing
/// `generation` prevents Wave 1 and Wave 2 from clearing each other's ownership or overwriting
/// newer results.
#[cfg(feature = "rayon")]
struct InFlightGuard<'a> {
    results: &'a WarmedTxs,
    position: usize,
    generation: u32,
    completed: bool,
}

#[cfg(feature = "rayon")]
impl<'a> InFlightGuard<'a> {
    fn finish(self, warmed: Option<WarmedTx>) {
        self.finish_if_not_aborted(warmed, None);
    }

    /// Completes an in-flight warm slot, serializing any `abort` check under the slot mutex so a
    /// concurrent revocation (`tail_monster_abort.store(true, Release)` + `mark_needs_overlay_warm`)
    /// cannot race with publication and lose the Wave-2 rewarm marker.
    fn finish_if_not_aborted(mut self, warmed: Option<WarmedTx>, abort: Option<&AtomicBool>) {
        self.completed = true;
        if let Some(entry) = self.results.slots.get(self.position) {
            let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.generation != self.generation {
                return;
            }
            slot.in_flight = false;
            slot.in_flight_started = None;
            entry.in_flight.store(false, Ordering::Release);
            let aborted = abort.is_some_and(|flag| flag.load(Ordering::Acquire));
            if !aborted && let Some(warmed) = warmed {
                slot.tx = Some(warmed);
                slot.needs_overlay_warm = false;
            }
            let ready = (slot.tx.is_some() || slot.needs_overlay_warm)
                && slot.rewarm_count < MAX_CONFLICT_REWARMS;
            entry.ready_for_wave2.store(ready, Ordering::Release);
            entry.cvar.notify_all();
        }
    }
}

#[cfg(feature = "rayon")]
impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed
            && let Some(entry) = self.results.slots.get(self.position)
        {
            let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.generation == self.generation {
                slot.in_flight = false;
                slot.in_flight_started = None;
                entry.in_flight.store(false, Ordering::Release);
                let ready = (slot.tx.is_some() || slot.needs_overlay_warm)
                    && slot.rewarm_count < MAX_CONFLICT_REWARMS;
                entry.ready_for_wave2.store(ready, Ordering::Release);
                entry.cvar.notify_all();
            }
        }
    }
}

enum WarmedBlockBinding {
    /// Created via [`WarmedTxs::new`] without a [`BlockTxCache`]; individual captures carry
    /// `(tx_hash, header_hash)` replay bindings so cross-block reuse is still rejected.
    Unbound,
    /// Permanently bound to an immutable `Arc<Block>` / `Arc<SealedBlock>` / `Arc<DecodedBlock>`
    /// through [`BlockTxCache`]; rejects every seeding, warming, and replay access from any other
    /// block.
    Bound(Arc<BlockTxCache>),
    /// Previously bound and detached prior to background drop; refuses all subsequent replay,
    /// warming, and seeding accesses.
    Detached,
}

/// One slot per transaction of a block, filled by the warmer and taken by execution.
pub struct WarmedTxs {
    slots: Box<[WarmedSlotEntry]>,
    /// Shared per-block transaction hash & sender cache and block-identity binding coordinated
    /// across prewarm seeding, warmer threads, and execution.
    binding: WarmedBlockBinding,
    /// How many of the block's transactions execution has finished.
    executed: AtomicUsize,
    /// Live committed intra-block state published by execution so idle warmer cores can
    /// re-warm conflicting transactions ahead of execution.
    #[cfg(feature = "rayon")]
    overlay: Arc<CommittedOverlay>,
    /// Weak identity of the parent `store` the warmer ran against, so `holds()` can prove
    /// `db.store` is the exact same live parent store without ABA reuse before skipping store
    /// probes.
    #[cfg(feature = "rayon")]
    parent_store: std::sync::OnceLock<WeakStoreRef>,
    /// Reading ahead of execution for transactions Core 0 runs itself (see [`ReadAhead`]).
    #[cfg(feature = "rayon")]
    read_ahead: Arc<ReadAhead>,
    /// Per-block cold-store classifier sampler handed off by [`LEVM::warm_block`] so
    /// [`Self::finish_cold_classifier`] records Core-0 execution reads and commits the block's
    /// transition only after both warming and execution have completed.
    #[cfg(feature = "rayon")]
    pending_sampler: std::sync::Mutex<Option<BlockReadSampler<'static>>>,
    /// Remaining block-wide wait budget (in nanoseconds) Core 0 may spend in [`Self::take_or_wait`].
    wait_budget_ns_left: AtomicU64,
}

impl WarmedTxs {
    pub fn new(transactions: usize) -> Self {
        Self::new_inner(transactions, WarmedBlockBinding::Unbound)
    }

    /// Creates per-block warming slots sharing `tx_cache` with block execution so warmer and
    /// executor coordinate single-flight sender recovery and reuse sealed `DecodedBlock` hashes.
    pub fn new_with_tx_cache(transactions: usize, tx_cache: Arc<BlockTxCache>) -> Self {
        Self::new_inner(transactions, WarmedBlockBinding::Bound(tx_cache))
    }

    fn new_inner(transactions: usize, binding: WarmedBlockBinding) -> Self {
        #[cfg(feature = "rayon")]
        let overlay = Arc::new(CommittedOverlay::default());
        Self {
            slots: (0..transactions)
                .map(|_| WarmedSlotEntry::default())
                .collect(),
            binding,
            executed: AtomicUsize::new(0),
            #[cfg(feature = "rayon")]
            read_ahead: Arc::new(ReadAhead::new(overlay.clone())),
            #[cfg(feature = "rayon")]
            pending_sampler: std::sync::Mutex::new(None),
            #[cfg(feature = "rayon")]
            overlay,
            #[cfg(feature = "rayon")]
            parent_store: std::sync::OnceLock::new(),
            wait_budget_ns_left: AtomicU64::new(
                u64::try_from(BLOCK_IN_FLIGHT_WAIT_BUDGET.as_nanos()).unwrap_or(u64::MAX),
            ),
        }
    }

    pub fn tx_cache(&self) -> Option<&BlockTxCache> {
        match &self.binding {
            WarmedBlockBinding::Bound(cache) => Some(cache),
            WarmedBlockBinding::Unbound | WarmedBlockBinding::Detached => None,
        }
    }

    /// Returns `true` iff this container is permitted to serve `header` and `txs` (bound to that
    /// exact immutable block, or unbound where per-capture provenance guards still apply).
    #[inline]
    fn matches_block(&self, header: &BlockHeader, txs: &[Transaction]) -> bool {
        match &self.binding {
            WarmedBlockBinding::Bound(cache) => cache.matches_bound_header_and_txs(header, txs),
            WarmedBlockBinding::Unbound => true,
            WarmedBlockBinding::Detached => false,
        }
    }

    /// Drops this container's strong reference to [`BlockTxCache`] (and its bound `Arc<Block>` /
    /// `Arc<SealedBlock>` / `Arc<DecodedBlock>`) synchronously before offloading the heavy slot
    /// maps to a background drop thread, so storage persistence can unwrap the block uniquely
    /// without cloning. Marks a previously bound container as detached so it can never be reused
    /// for another block afterward.
    pub fn detach_tx_cache(&mut self) {
        if matches!(self.binding, WarmedBlockBinding::Bound(_)) {
            self.binding = WarmedBlockBinding::Detached;
        }
    }

    /// Finalizes the per-block cold-store classifier sample after both warming and Core-0
    /// execution have completed so all ordinary execution store reads are accounted for before
    /// any deferred cache-hit votes or mode transitions are applied.
    #[cfg(feature = "rayon")]
    pub fn finish_cold_classifier(&self) {
        let sampler = self
            .pending_sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(sampler) = sampler {
            let stats = &self.read_ahead.stats;
            sampler.record_execution_reads(
                stats.execution_disk_reads.load(Ordering::Relaxed),
                stats.execution_backend_reads.load(Ordering::Relaxed),
            );
            sampler.record_wave1_reads(
                stats.wave1_disk_reads.load(Ordering::Relaxed),
                stats.wave1_store_reads.load(Ordering::Relaxed),
            );
            sampler.finish();
        }
    }

    #[cfg(feature = "rayon")]
    pub fn set_parent_store(&self, store: &Arc<dyn Database>) {
        let _ = self.parent_store.set(WeakStoreRef::new(store));
    }

    #[cfg(feature = "rayon")]
    fn matches_parent_store(&self, store: &Arc<dyn Database>) -> bool {
        self.parent_store.get().is_some_and(|s| s.matches(store))
    }

    /// Seeds transaction slots from pre-slot mempool-warmed results whose header environment is
    /// compatible with `header` and `chain_config`, so execution can replay them at `t = 0` and
    /// Wave 1 skips them. Uses a short `prewarmed.inner` lock hold with zero dirty-key scanning
    /// on the import critical path, and probes `GLOBAL_SIGNER_CACHE` outside the lock for matched
    /// transactions.
    #[cfg(feature = "rayon")]
    pub fn seed_from_prewarmed(
        &self,
        txs: &[Transaction],
        header: &BlockHeader,
        chain_config: &ethrex_common::types::ChainConfig,
        prewarmed: &PrewarmedTxMap,
        crypto: &dyn Crypto,
    ) -> usize {
        self.seed_from_prewarmed_with_trie_hints(txs, header, chain_config, prewarmed, crypto)
            .0
    }

    /// Like [`Self::seed_from_prewarmed`], also returning immutable `Arc<PrewarmDirtyKeys>`
    /// handles for seeded entries so the warmer thread can inspect unwarmed dirty trie keys
    /// completely lock-free without ever locking `entry.slot` while Core 0 runs `try_lock`.
    #[cfg(feature = "rayon")]
    pub fn seed_from_prewarmed_with_trie_hints(
        &self,
        txs: &[Transaction],
        header: &BlockHeader,
        chain_config: &ethrex_common::types::ChainConfig,
        prewarmed: &PrewarmedTxMap,
        crypto: &dyn Crypto,
    ) -> (usize, Vec<Arc<PrewarmDirtyKeys>>) {
        if !crypto.is_native_crypto()
            || !self.matches_block(header, txs)
            || txs.is_empty()
            || prewarmed.is_empty()
        {
            return (0, Vec::new());
        }
        let evm_config = EVMConfig::new_from_chain_config(chain_config, header);
        let Ok(base_blob_fee_per_gas) =
            get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)
        else {
            return (0, Vec::new());
        };
        // Match captures by hash first (reusing sealed `DecodedBlock` hashes when bound so
        // over-cap/frame transactions never re-encode/re-hash) without probing
        // `GLOBAL_SIGNER_CACHE` for unmatched transactions; only matched captures with missing
        // cached senders probe `GLOBAL_SIGNER_CACHE` once below, leaving unmatched misses to
        // parallel sender recovery.
        let use_local_cache = Transaction::crypto_allows_tx_cache(crypto);
        let bound_cache = self.tx_cache().filter(|c| c.matches_bound_slice(txs));
        let hashes: Vec<H256> = (0..txs.len())
            .map(|pos| match bound_cache {
                Some(cache) => cache.tx_hash_at(txs, pos, crypto),
                None => txs[pos].verified_canonical_hash(crypto),
            })
            .collect();
        let mut matched = Vec::new();
        // Bound `prewarmed.inner` lock holds into short batches and stop immediately once the
        // map drains so concurrent background prewarmers are never stalled across huge blocks.
        const SEED_LOCK_BATCH: usize = 64;
        for (batch_idx, chunk) in hashes.chunks(SEED_LOCK_BATCH).enumerate() {
            let base = batch_idx * SEED_LOCK_BATCH;
            let mut inner = prewarmed
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if inner.map.is_empty() {
                break;
            }
            for (offset, tx_hash) in chunk.iter().enumerate() {
                let pos = base + offset;
                if let Some((warmed, dirty, bytes)) = inner.map.remove(tx_hash) {
                    inner.total_bytes = inner.total_bytes.saturating_sub(bytes);
                    matched.push((pos, *tx_hash, &txs[pos], warmed, dirty));
                    if inner.map.is_empty() {
                        break;
                    }
                }
            }
            if inner.map.is_empty() {
                break;
            }
        }
        // Install matched captures strictly outside `prewarmed.inner`.
        let mut seeded = 0usize;
        let mut hints = Vec::with_capacity(matched.len());
        for (pos, tx_hash, tx, warmed, dirty) in matched {
            if use_local_cache
                && tx.sealed_sender_cache().is_none()
                && bound_cache
                    .and_then(|c| c.cached_sender_at(txs, pos))
                    .is_none()
            {
                if let Some(cache) = bound_cache {
                    let _ = cache.probe_global_signer_cache_at(txs, pos, crypto);
                } else {
                    let _ = tx.probe_global_signer_cache_no_public_cache(crypto);
                }
            }
            if warmed.provenance.tx_hash == tx_hash
                && warmed.provenance.parent_hash == header.parent_hash
                && warmed.provenance.header_hash.is_none()
                && warmed
                    .provenance
                    .matches_evm_config(chain_config.chain_id, &evm_config)
                && warmed.prewarm_env_compatible(header, base_blob_fee_per_gas, tx)
                && let Some(entry) = self.slots.get(pos)
            {
                let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.tx.is_none() && !slot.in_flight {
                    slot.tx = Some(warmed);
                    entry.ready_for_wave2.store(true, Ordering::Release);
                    seeded += 1;
                    if let Some(dirty) = dirty {
                        hints.push(dirty);
                    }
                }
            }
        }
        (seeded, hints)
    }

    /// Source-compatible wrapper for [`Self::collect_seeded_unwarmed_trie_keys_at`] that treats
    /// idle coverage as conservative/unverified (`u64::MAX`) when the caller does not supply a
    /// quiescent trie commit generation.
    #[cfg(feature = "rayon")]
    pub fn collect_seeded_unwarmed_trie_keys(
        &self,
        hints: &[Arc<PrewarmDirtyKeys>],
        coinbase: Address,
        sink: &dyn WarmWritesSink,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> (Vec<(Address, H256)>, Vec<Address>) {
        self.collect_seeded_unwarmed_trie_keys_at(hints, coinbase, u64::MAX, sink, should_stop)
    }

    /// Collects bounded unwarmed dirty trie keys from immutable seeded [`PrewarmDirtyKeys`]
    /// handles on the warmer thread (off the `engine_newPayload` startup critical path and with
    /// ZERO lock acquisitions on `PrewarmedTxMap` or `entry.slot`, so Core 0's `try_lock` never
    /// sees contention), honoring `sink.remaining_budget()`, `MAX_SPECULATIVE_WRITE_VISITS`, and
    /// `should_stop`. Keeps early replayed captures eligible since the streaming merkleizer still
    /// drains their buffered updates.
    #[cfg(feature = "rayon")]
    pub fn collect_seeded_unwarmed_trie_keys_at(
        &self,
        hints: &[Arc<PrewarmDirtyKeys>],
        coinbase: Address,
        current_commit_gen: u64,
        sink: &dyn WarmWritesSink,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> (Vec<(Address, H256)>, Vec<Address>) {
        PrewarmDirtyKeys::collect_unwarmed_trie_keys(
            hints,
            coinbase,
            current_commit_gen,
            &|| sink.remaining_budget(),
            should_stop,
        )
    }

    #[cfg(feature = "rayon")]
    fn has_warmed(&self, position: usize) -> bool {
        self.slots.get(position).is_some_and(|entry| {
            let slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
            slot.tx.is_some() || slot.in_flight || slot.rewarm_count > 0
        })
    }

    #[cfg(feature = "rayon")]
    fn mark_needs_overlay_warm(&self, position: usize) {
        if let Some(entry) = self.slots.get(position) {
            let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
            slot.needs_overlay_warm = true;
            if !slot.in_flight && slot.rewarm_count < MAX_CONFLICT_REWARMS {
                entry.ready_for_wave2.store(true, Ordering::Release);
            }
        }
    }

    #[cfg(feature = "rayon")]
    fn is_in_flight(&self, position: usize) -> bool {
        self.slots
            .get(position)
            .is_some_and(|entry| entry.in_flight.load(Ordering::Acquire))
    }

    #[cfg(feature = "rayon")]
    fn try_begin_in_flight(&self, position: usize) -> Option<InFlightGuard<'_>> {
        let entry = self.slots.get(position)?;
        let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.in_flight || slot.tx.is_some() {
            return None;
        }
        slot.generation = slot.generation.wrapping_add(1);
        slot.in_flight = true;
        slot.in_flight_started = Some(std::time::Instant::now());
        entry.in_flight.store(true, Ordering::Release);
        entry.ready_for_wave2.store(false, Ordering::Release);
        Some(InFlightGuard {
            results: self,
            position,
            generation: slot.generation,
            completed: false,
        })
    }

    /// Atomically checks whether `slots[position]` holds a `WarmedTx` that is stale relative to
    /// `overlay` at `cid` — or is a split heavy-sender transaction waiting for its sender's
    /// committed nonce — and, if so, claims it for Wave-2 re-warming. Performs a lock-free
    /// pre-check on `ready_for_wave2` and `checked_cid` before touching `overlay.log`, and
    /// acquires `overlay.log` once before `slots[position]` to keep a strict lock order.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn try_claim_stale(
        &self,
        position: usize,
        cid: usize,
        tx_sender: Address,
        tx_nonce: u64,
        store: &dyn Database,
        coinbase: Address,
        max_rewarms: u8,
    ) -> Option<InFlightGuard<'_>> {
        let entry = self.slots.get(position)?;
        if !entry.ready_for_wave2.load(Ordering::Acquire)
            || entry.checked_cid.load(Ordering::Acquire) >= cid
        {
            return None;
        }
        let log = self.overlay.log.read().ok()?;
        let known_nonce = log
            .latest_account(tx_sender, cid)
            .map(|a| a.nonce)
            .or_else(|| store.cached_account_state(tx_sender).map(|a| a.nonce));
        let exact_sender_nonce_committed = known_nonce == Some(tx_nonce);
        let sender_nonce_ok = known_nonce.is_none_or(|n| n == tx_nonce);
        let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.in_flight || slot.rewarm_count >= max_rewarms || slot.checked_cid >= cid {
            if slot.rewarm_count >= max_rewarms {
                entry.ready_for_wave2.store(false, Ordering::Release);
            }
            return None;
        }
        if !sender_nonce_ok {
            slot.checked_cid = cid;
            entry.checked_cid.store(cid, Ordering::Release);
            return None;
        }
        if slot.tx.is_none() {
            if !slot.needs_overlay_warm || !exact_sender_nonce_committed {
                if known_nonce.is_some() {
                    slot.checked_cid = cid;
                    entry.checked_cid.store(cid, Ordering::Release);
                }
                return None;
            }
            slot.checked_cid = cid;
            entry.checked_cid.store(cid, Ordering::Release);
            slot.generation = slot.generation.wrapping_add(1);
            slot.in_flight = true;
            slot.in_flight_started = Some(std::time::Instant::now());
            entry.in_flight.store(true, Ordering::Release);
            slot.rewarm_count = slot.rewarm_count.saturating_add(1);
            entry.ready_for_wave2.store(false, Ordering::Release);
            return Some(InFlightGuard {
                results: self,
                position,
                generation: slot.generation,
                completed: false,
            });
        }
        let is_stale = slot
            .tx
            .as_ref()
            .is_some_and(|w| w.is_stale_with_log(&log, cid, coinbase));
        slot.checked_cid = cid;
        entry.checked_cid.store(cid, Ordering::Release);
        if !is_stale {
            return None;
        }
        slot.tx = None;
        slot.generation = slot.generation.wrapping_add(1);
        slot.in_flight = true;
        slot.in_flight_started = Some(std::time::Instant::now());
        entry.in_flight.store(true, Ordering::Release);
        slot.rewarm_count = slot.rewarm_count.saturating_add(1);
        entry.ready_for_wave2.store(false, Ordering::Release);
        Some(InFlightGuard {
            results: self,
            position,
            generation: slot.generation,
            completed: false,
        })
    }

    #[cfg(feature = "rayon")]
    fn put(&self, position: usize, warmed: WarmedTx) {
        if let Some(entry) = self.slots.get(position) {
            let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
            // Never overwrite a slot that Wave-2 has already claimed (`in_flight`), already
            // populated, or already re-warmed against a newer committed overlay.
            if slot.in_flight || slot.tx.is_some() || slot.rewarm_count > 0 {
                return;
            }
            slot.tx = Some(warmed);
            entry
                .ready_for_wave2
                .store(slot.rewarm_count < MAX_CONFLICT_REWARMS, Ordering::Release);
            entry.cvar.notify_all();
        }
    }

    #[cfg(feature = "rayon")]
    fn take(&self, position: usize) -> Option<WarmedTx> {
        let entry = self.slots.get(position)?;
        let mut slot = entry.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = slot.tx.take();
        entry.ready_for_wave2.store(false, Ordering::Release);
        taken
    }

    /// Marks block execution finished and wakes any waiting Wave-2 and Tier-3 read-ahead workers.
    pub fn finish(&self) {
        #[cfg(feature = "rayon")]
        {
            self.overlay.finish();
            self.read_ahead.wake_all();
        }
    }

    /// Takes the warmed transaction at `position` without waiting or parking on a contended slot
    /// lock (e.g. if a Wave-2 worker currently holds it in `try_claim_stale`).
    fn take_now(&self, position: usize) -> Option<WarmedTx> {
        let entry = self.slots.get(position)?;
        let mut slot = match entry.slot.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let taken = slot.tx.take();
        #[cfg(feature = "rayon")]
        entry.ready_for_wave2.store(false, Ordering::Release);
        taken
    }

    /// Computes the gas-proportional per-transaction wait timeout for `tx_gas_limit` under the
    /// remaining block-wide wait budget, returning `None` when Core 0 should not park waiting.
    fn wait_timeout_for(&self, tx_gas_limit: u64) -> Option<std::time::Duration> {
        if tx_gas_limit < IN_FLIGHT_WAIT_MIN_GAS {
            return None;
        }
        let budget_ns = self.wait_budget_ns_left.load(Ordering::Relaxed);
        if budget_ns == 0 {
            return None;
        }
        // At the admission threshold this allows 750 µs. All eligible transactions
        // share the remaining block budget, including those whose result fails validation.
        let gas_cap =
            std::time::Duration::from_micros(tx_gas_limit / 2_000).min(IN_FLIGHT_WAIT_MAX_BUDGET);
        Some(gas_cap.min(std::time::Duration::from_nanos(budget_ns)))
    }

    /// Takes the warmed transaction at `position`, waiting up to the gas-proportional budget
    /// (bounded by worker progress and the block-wide [`BLOCK_IN_FLIGHT_WAIT_BUDGET`]) when a
    /// warmer worker is already well into executing a heavy transaction.
    fn take_or_wait(&self, position: usize, tx_gas_limit: u64) -> Option<WarmedTx> {
        let Some(timeout) = self.wait_timeout_for(tx_gas_limit) else {
            return self.take_now(position);
        };
        self.take_or_wait_inner(position, timeout, true)
    }

    #[cfg(all(test, feature = "rayon"))]
    fn take_or_wait_timeout(
        &self,
        position: usize,
        timeout: std::time::Duration,
    ) -> Option<WarmedTx> {
        self.take_or_wait_inner(position, timeout, false)
    }

    fn take_or_wait_inner(
        &self,
        position: usize,
        timeout: std::time::Duration,
        respect_progress: bool,
    ) -> Option<WarmedTx> {
        #[cfg(feature = "rayon")]
        if rayon::current_thread_index().is_some() {
            return self.take(position);
        }
        let entry = self.slots.get(position)?;
        let mut slot = match entry.slot.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let mut wait_start: Option<std::time::Instant> = None;
        let mut deadline: Option<std::time::Instant> = None;
        while slot.tx.is_none() && slot.in_flight {
            let now = std::time::Instant::now();
            let effective_timeout = if respect_progress {
                match slot.in_flight_started {
                    Some(started) => {
                        let elapsed = now.saturating_duration_since(started);
                        if elapsed < IN_FLIGHT_MIN_ELAPSED {
                            break;
                        }
                        timeout.min(
                            elapsed
                                .saturating_mul(2)
                                .saturating_add(std::time::Duration::from_micros(500)),
                        )
                    }
                    None => timeout,
                }
            } else {
                timeout
            };
            let _ = wait_start.get_or_insert(now);
            let dl = *deadline.get_or_insert(now + effective_timeout);
            let Some(remaining) = dl.checked_duration_since(now) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            #[cfg(test)]
            entry.waiters.fetch_add(1, Ordering::Release);
            let (next, wait_res) = entry
                .cvar
                .wait_timeout(slot, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            slot = next;
            if wait_res.timed_out() {
                break;
            }
        }
        if let Some(started) = wait_start {
            let waited_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            // Deduct actual waited time from the block-wide wait budget (saturating at 0).
            // `AtomicU64::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
            #[allow(deprecated)]
            let _ = self.wait_budget_ns_left.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |left| Some(left.saturating_sub(waited_ns)),
            );
        }
        #[cfg(feature = "rayon")]
        entry.ready_for_wave2.store(false, Ordering::Release);
        slot.tx.take()
    }

    /// Whether execution has finished every transaction of `unit`, so warming it would only
    /// take cores and disk reads from the units still ahead of execution.
    #[cfg(feature = "rayon")]
    fn passed(&self, unit: &WarmUnit<'_>) -> bool {
        self.executed.load(Ordering::Relaxed) > unit.last_position()
    }
}

/// Keys a discovery pass asked for that the warming cache did not hold yet.
#[cfg(feature = "rayon")]
#[derive(Default)]
struct WarmMisses {
    accounts: SeededHashSet<Address>,
    slots: SeededHashSet<(Address, H256)>,
    codes: SeededHashSet<H256>,
    code_lengths: SeededHashSet<H256>,
}

#[cfg(feature = "rayon")]
impl WarmMisses {
    fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.slots.is_empty()
            && self.codes.is_empty()
            && self.code_lengths.is_empty()
    }

    fn len(&self) -> usize {
        self.accounts.len() + self.slots.len() + self.codes.len() + self.code_lengths.len()
    }

    /// Adds the keys of `other`.
    fn extend(&mut self, other: WarmMisses) {
        self.accounts.extend(other.accounts);
        self.slots.extend(other.slots);
        self.codes.extend(other.codes);
        self.code_lengths.extend(other.code_lengths);
    }

    /// Drops the keys `seen` holds and adds the others to it.
    fn retain_unseen(&mut self, seen: &mut WarmMisses) {
        self.accounts.retain(|key| seen.accounts.insert(*key));
        self.slots.retain(|key| seen.slots.insert(*key));
        self.codes.retain(|key| seen.codes.insert(*key));
        self.code_lengths
            .retain(|key| seen.code_lengths.insert(*key));
    }

    /// Keys these misses are charged against a read-ahead's key budget: one per key, and one
    /// more per account for the bytecode fetching it may read (see [`ReadAhead::grant`]).
    fn charged_keys(&self) -> usize {
        self.len() + self.accounts.len()
    }

    /// Keeps misses charged at most `keep` keys ([`Self::charged_keys`]): accounts first, then
    /// bytecodes, bytecode lengths and slots.
    fn keep_first(&mut self, keep: usize) {
        let mut left = keep;
        let accounts = self.accounts.len().min(left / 2);
        left -= accounts * 2;
        let mut cut = |len: usize| {
            let kept = len.min(left);
            left -= kept;
            kept
        };
        let codes = cut(self.codes.len());
        let code_lengths = cut(self.code_lengths.len());
        let slots = cut(self.slots.len());
        if accounts < self.accounts.len() {
            self.accounts = std::mem::take(&mut self.accounts)
                .into_iter()
                .take(accounts)
                .collect();
        }
        if codes < self.codes.len() {
            self.codes = std::mem::take(&mut self.codes)
                .into_iter()
                .take(codes)
                .collect();
        }
        if code_lengths < self.code_lengths.len() {
            self.code_lengths = std::mem::take(&mut self.code_lengths)
                .into_iter()
                .take(code_lengths)
                .collect();
        }
        if slots < self.slots.len() {
            self.slots = std::mem::take(&mut self.slots)
                .into_iter()
                .take(slots)
                .collect();
        }
    }
}

/// What a discovery rerun of one transaction returns.
#[cfg(feature = "rayon")]
type RerunReport = Result<Result<ExecutionReport, VMError>, EvmError>;

/// Reruns a heavy transaction over a discovery view, cancelled when the given check holds.
#[cfg(feature = "rayon")]
type HeavyTxRerun<'a> = dyn FnMut(Arc<DiscoveryDb>, &(dyn Fn() -> bool + Sync)) -> RerunReport + 'a;

/// Gas a discovery rerun is charged: the gas it metered before any refund, at most its gas
/// limit, or its whole limit when it did not finish. Before Amsterdam a report's `gas_used` is
/// net of refunds, so the refunds the rerun accrued are added back to what it spent: a refund,
/// such as clearing a slot a retry answered as non-zero, never returns budget to the lane.
#[cfg(feature = "rayon")]
fn rerun_gas_used(report: &RerunReport, gas_limit: u64) -> u64 {
    match report {
        Ok(Ok(report)) => report
            .gas_used
            .max(report.gas_spent.saturating_add(report.gas_refunded))
            .min(gas_limit),
        _ => gas_limit,
    }
}

/// Whether a rerun's report ends with `InvalidOpcode` at the top level: the `INVALID` instruction
/// or an undefined opcode in the transaction's own call frame.
#[cfg(feature = "rayon")]
fn halted_on_invalid(report: &RerunReport) -> bool {
    matches!(
        report,
        Ok(Ok(ExecutionReport {
            result: TxResult::Revert(VMError::ExceptionalHalt(
                ethrex_levm::errors::ExceptionalHalt::InvalidOpcode
            )),
            ..
        }))
    )
}

/// Whether a rerun's report ends with a revert carrying Solidity's division-by-zero panic,
/// `Panic(0x12)`.
#[cfg(feature = "rayon")]
fn reverted_on_division_by_zero(report: &RerunReport) -> bool {
    const PANIC_SELECTOR: [u8; 4] = [0x4e, 0x48, 0x7b, 0x71];
    const DIVISION_BY_ZERO: u8 = 0x12;
    matches!(
        report,
        Ok(Ok(ExecutionReport {
            result: TxResult::Revert(VMError::RevertOpcode),
            output,
            ..
        })) if output.len() == 36
            && output[..4] == PANIC_SELECTOR
            && output[4..35].iter().all(|byte| *byte == 0)
            && output[35] == DIVISION_BY_ZERO
    )
}

/// What the next rerun of a discovery round answers for missing slots, after a rerun that
/// answered `answered` and ended with `report`, or `None` when the round is done. The ladder:
/// - 1, the first answer, passes checks that a stored value exists, is positive or is a time in
///   the past.
/// - After 1, a division by zero (an `InvalidOpcode` halt, as older compilers emit, or a
///   `Panic(0x12)` revert) is retried with [`NONZERO_SLOT_ANSWER`]: the divisor is a field packed
///   above the low byte of a slot, which 1 leaves at zero.
/// - Any other failure, or a failure after [`NONZERO_SLOT_ANSWER`], is retried with 0, which
///   passes checks that a stored value is still unset, such as a claim made only once.
///
/// A rerun that succeeded, or that failed after answering 0, ends the round. Other panics after
/// 1 go to 0, not to [`NONZERO_SLOT_ANSWER`]: they come from values the answer made up, and a
/// pass with every byte set runs loops and lengths up to garbage.
#[cfg(feature = "rayon")]
fn next_slot_answer(answered: U256, report: &RerunReport) -> Option<U256> {
    let failed = matches!(
        report,
        Ok(Ok(ExecutionReport {
            result: TxResult::Revert(_),
            ..
        }))
    );
    if !failed || answered.is_zero() {
        return None;
    }
    if answered == U256::one()
        && (halted_on_invalid(report) || reverted_on_division_by_zero(report))
    {
        return Some(U256::from_big_endian(&NONZERO_SLOT_ANSWER));
    }
    Some(U256::zero())
}

/// A view of the warming cache that never waits on the store. Keys the cache holds are
/// answered from it; any other key is recorded and answered as absent (an empty account, a
/// zero slot, empty code), so the transaction keeps running and asks for the keys it reads
/// next instead of stopping for each one. A transaction makes most of its reads one after
/// another, each waiting on the disk; a pass over this view finds them a few at a time per
/// dependency step, and the found keys are then fetched together. A read-ahead retry answers
/// missing slots with a non-zero value instead (see [`ReadAhead::discovery_round`]); the view
/// never writes an answer into the cache.
#[cfg(feature = "rayon")]
struct DiscoveryDb {
    cache: Arc<dyn Database>,
    misses: std::sync::Mutex<WarmMisses>,
    /// What a storage slot the cache lacks reads as.
    missing_slot: U256,
    /// Whether the view has answered anything the cache lacks (a slot, an account, a bytecode or
    /// its length), after which precompile calls stop using the block's precompile cache: their
    /// inputs may hold that answer.
    answered_synthetic: AtomicBool,
    /// Counts only hits on entries held by a cache that outlives the block (the flat state
    /// cache, the store's bytecode cache), as evidence that the store is warm. A key fetched
    /// earlier in the same block into such a cache counts too.
    observed_reads: AtomicUsize,
}

#[cfg(feature = "rayon")]
impl DiscoveryDb {
    fn new(cache: Arc<dyn Database>) -> Self {
        Self {
            cache,
            misses: std::sync::Mutex::new(WarmMisses::default()),
            missing_slot: U256::zero(),
            answered_synthetic: AtomicBool::new(false),
            observed_reads: AtomicUsize::new(0),
        }
    }

    /// A view answering the storage slots the cache lacks with `missing_slot`. Once it has
    /// answered anything the cache lacks it no longer uses the block's precompile cache, so
    /// nothing derived from an answer is kept beyond the rerun; until then every value it gave
    /// was read from the cache, and the precompile cache is shared as usual.
    fn answering_missing_slots(cache: Arc<dyn Database>, missing_slot: U256) -> Self {
        Self {
            missing_slot,
            ..Self::new(cache)
        }
    }

    // A poisoned lock must not drop misses: an empty `WarmMisses` means "every read came
    // from the cache", which lets the pass's results be kept as parent-state results. Recover
    // the guard instead, so a recorded miss is never lost and a pass is never mistaken for a
    // clean one.
    fn record(&self, add: impl FnOnce(&mut WarmMisses)) {
        let mut misses = self
            .misses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        add(&mut misses);
    }

    fn take_misses(&self) -> WarmMisses {
        let mut misses = self
            .misses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *misses)
    }

    fn observed_reads(&self) -> usize {
        self.observed_reads.load(Ordering::Relaxed)
    }
}

#[cfg(feature = "rayon")]
impl Database for DiscoveryDb {
    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        if let Some((state, resident)) = self.cache.cached_account_state_with_residency(address) {
            if resident {
                self.observed_reads.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(state);
        }
        self.record(|misses| {
            misses.accounts.insert(address);
        });
        self.answered_synthetic.store(true, Ordering::Relaxed);
        Ok(ethrex_common::types::AccountState::default())
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        if let Some((value, resident)) =
            self.cache.cached_storage_value_with_residency(address, key)
        {
            if resident {
                self.observed_reads.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(value);
        }
        self.record(|misses| {
            misses.slots.insert((address, key));
        });
        self.answered_synthetic.store(true, Ordering::Relaxed);
        Ok(self.missing_slot)
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.cache.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.cache.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.cache.cached_account_code(code_hash) {
            if self.cache.has_resident_code(code_hash) {
                self.observed_reads.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(code);
        }
        self.record(|misses| {
            misses.codes.insert(code_hash);
        });
        self.answered_synthetic.store(true, Ordering::Relaxed);
        Ok(Code::default())
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH {
            if let Some(meta) = self.cache.cached_code_metadata(code_hash) {
                if self.cache.has_resident_code(code_hash) {
                    self.observed_reads.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(meta);
            }
            self.record(|misses| {
                misses.code_lengths.insert(code_hash);
            });
            self.answered_synthetic.store(true, Ordering::Relaxed);
        }
        Ok(ethrex_common::types::CodeMetadata { length: 0 })
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        if self.answered_synthetic.load(Ordering::Relaxed) {
            None
        } else {
            self.cache.precompile_cache()
        }
    }
}

/// While warming reads come from memory, one unit in this many still runs discovery passes.
#[cfg(feature = "rayon")]
const DISCOVERY_PROBE_EVERY: usize = 16;

/// Gas limit from which a warming unit counts as heavy and may start ahead of block order.
#[cfg(feature = "rayon")]
const HEAVY_UNIT_GAS: u64 = 300_000;

/// Gas limit above which a discovery probe is skipped when the store is warm, so heavy
/// transactions never burn extra passes just to sample store latency.
#[cfg(feature = "rayon")]
const WARM_PROBE_MAX_GAS: u64 = 200_000;

/// Gas limit from which cold-store discovery is capped to [`HEAVY_DISCOVERY_PASSES`] passes
/// so CPU-heavy transactions publish quickly rather than looping up to 16 times.
#[cfg(feature = "rayon")]
const HEAVY_DISCOVERY_GAS: u64 = 500_000;

/// Maximum discovery passes for heavy units when the store is cold.
#[cfg(feature = "rayon")]
const HEAVY_DISCOVERY_PASSES: usize = 3;

/// Order in which Wave 1's heavy lanes take heavy units, lowest first:
/// - units discovered up front go first, so their discovery starts as warming does instead of
///   after execution has reached them;
/// - then multi-Mgas units (at least [`ULTRA_HEAVY_UNIT_GAS`]) wherever they sit, so they finish
///   before execution arrives;
/// - then heavy transactions in the first [`HEAD_PRIORITY_POS`] positions, so top-of-block
///   bundles are warmed before execution reaches them;
/// - then the rest; within each tier, heaviest first.
#[cfg(feature = "rayon")]
fn heavy_unit_priority(
    first_position: usize,
    unit_gas: u64,
    upfront: bool,
) -> (bool, u8, std::cmp::Reverse<u64>) {
    let tier = if unit_gas >= ULTRA_HEAVY_UNIT_GAS {
        0
    } else if first_position < HEAD_PRIORITY_POS {
        1
    } else {
        2
    };
    (!upfront, tier, std::cmp::Reverse(unit_gas))
}

/// Positions of the transactions at the top of a block whose heavy units Wave 1 warms before
/// later ones (see [`heavy_unit_priority`]).
#[cfg(feature = "rayon")]
const HEAD_PRIORITY_POS: usize = 32;

/// Gas limit from which Wave 1's heavy lanes take a unit before the top-of-block ones (see
/// [`heavy_unit_priority`]).
#[cfg(feature = "rayon")]
const ULTRA_HEAVY_UNIT_GAS: u64 = 2_000_000;

/// Discovery passes Wave 1 runs for a unit before running it against the store, and whether they
/// are an up-front discovery of a heavy transaction ([`LEVM::discover_heavy_tx_up_front`]).
/// `discovery` says whether warming may discover at all, `cold` whether the store's reads are
/// cold, `single` whether the unit is one transaction execution can take results for, and
/// `probe_turn` whether it is the unit's turn for a warm-store probe.
#[cfg(feature = "rayon")]
fn unit_discovery_passes(
    discovery: bool,
    cold: bool,
    single: bool,
    unit_gas: u64,
    probe_turn: bool,
) -> (usize, bool) {
    if !discovery {
        return (0, false);
    }
    // A heavy transaction is discovered up front on a cold store and a warm one alike: on a warm
    // store its own state may still be cold, and execution would otherwise read it one key at a
    // time until it posts a read-ahead.
    if single && unit_gas > HEAVY_UPFRONT_DISCOVERY_GAS {
        return (HEAVY_UPFRONT_DISCOVERY_ROUNDS, true);
    }
    // While reads come from memory, discovery passes only burn CPU rerunning warm transactions
    // (and any genuinely cold heavy tx is caught on-demand by Tier-3 `ReadAhead`). Keep a single
    // lightweight probe every `DISCOVERY_PROBE_EVERY` units so `DISK_READ_SHARE_PPM` stays current.
    let passes = if cold {
        if unit_gas >= HEAVY_DISCOVERY_GAS {
            HEAVY_DISCOVERY_PASSES
        } else {
            DISCOVERY_PASSES
        }
    } else if probe_turn && unit_gas < WARM_PROBE_MAX_GAS {
        1
    } else {
        0
    };
    (passes, false)
}

/// Maximum Wave-2 conflict re-warm attempts per transaction slot so pathological chains stay bounded.
#[cfg(feature = "rayon")]
const MAX_CONFLICT_REWARMS: u8 = 3;

/// Bounded lookahead window (in transactions ahead of execution) scanned by Wave-2 workers
/// so high-tx-count blocks never incur O(N^2) lock contention.
#[cfg(feature = "rayon")]
const WAVE2_LOOKAHEAD_WINDOW: usize = 128;

/// Minimum gas limit for a tail transaction (`pos >= HEAD_PRE_RECOVER_TXS`) to be pre-launched
/// on a dedicated worker alongside `head_workers` before full tail sender recovery completes.
#[cfg(feature = "rayon")]
const TAIL_MONSTER_PRELAUNCH_MIN_GAS: u64 = 4_000_000;

/// Upper bound on tail signature recoveries inspected while selecting a pre-launch monster so
/// adversarial blocks full of high-gas head-sender transactions never stall tail recovery.
#[cfg(feature = "rayon")]
const MAX_TAIL_MONSTER_SCAN_RECOVERIES: usize = 8;

/// Selects the highest-gas-limit tail transaction with gas limit at least
/// [`TAIL_MONSTER_PRELAUNCH_MIN_GAS`] (tie-broken by earliest position) whose recovered sender is
/// not in `head_senders`. Inspects at most [`MAX_TAIL_MONSTER_SCAN_RECOVERIES`] candidates and
/// respects `should_stop`. Transactions whose sender fails recovery are skipped here so the normal
/// full-tail recovery path surfaces the exact consensus error.
#[cfg(feature = "rayon")]
fn select_tail_monster_prelaunch<'a>(
    full_txs: &'a [Transaction],
    tail_offset: usize,
    head_senders: &FxHashSet<Address>,
    tx_cache: Option<&BlockTxCache>,
    crypto: &dyn Crypto,
    should_stop: &dyn Fn() -> bool,
) -> Option<WarmUnit<'a>> {
    if should_stop() || tail_offset >= full_txs.len() {
        return None;
    }
    // Keep only the top MAX_TAIL_MONSTER_SCAN_RECOVERIES candidates in bounded space so large
    // blocks never allocate or sort an unbounded vector before full-tail recovery starts.
    let mut top: Vec<(u64, usize, &'a Transaction)> =
        Vec::with_capacity(MAX_TAIL_MONSTER_SCAN_RECOVERIES + 1);
    for (offset, tx) in full_txs[tail_offset..].iter().enumerate() {
        if should_stop() {
            return None;
        }
        let gas = tx.gas_limit();
        if gas < TAIL_MONSTER_PRELAUNCH_MIN_GAS {
            continue;
        }
        let entry = (gas, tail_offset + offset, tx);
        let pos_idx = top.partition_point(|&(g, p, _)| {
            (std::cmp::Reverse(g), p) < (std::cmp::Reverse(entry.0), entry.1)
        });
        if pos_idx < MAX_TAIL_MONSTER_SCAN_RECOVERIES {
            top.insert(pos_idx, entry);
            if top.len() > MAX_TAIL_MONSTER_SCAN_RECOVERIES {
                top.pop();
            }
        }
    }

    for (_, pos, tx) in top {
        if should_stop() {
            return None;
        }
        let sender_res = match tx_cache {
            Some(cache) => cache.tx_sender_at(full_txs, pos, crypto),
            None => tx.sender(crypto),
        };
        if let Ok(sender) = sender_res
            && !head_senders.contains(&sender)
        {
            return Some(WarmUnit {
                sender,
                txs: vec![tx],
                tx_hashes: Vec::new(),
                positions: vec![pos],
                split: false,
                prior_head_sender: false,
            });
        }
    }
    None
}

/// Shared sizing helper for the Wave-2 conflict re-warm pool and Wave-1's core reservation.
#[cfg(feature = "rayon")]
fn wave2_pool_threads(fast_cpus: usize) -> usize {
    match fast_cpus {
        0..=7 => 1,
        8..=12 => 2,
        _ => 3,
    }
}

/// Disposes a panic payload safely without letting a panicking destructor (or chain of panicking
/// destructors) unwind across a Rayon scope or block-pipeline join boundary.
pub fn dispose_panic_payload(mut payload: Box<dyn std::any::Any + Send + 'static>) {
    for _ in 0..8 {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload))) {
            Ok(()) => return,
            Err(next) => payload = next,
        }
    }
    std::mem::forget(payload);
}

/// Runs `lanes` helper closures on `pool` concurrently with `body` on the calling thread via
/// `pool.in_place_scope`, containing all panics inside each task before they reach Rayon's
/// `ScopeBase::job_panicked` (where a second panic with a panicking destructor could unwind
/// before the completion latch drains). If `body` panics, `on_body_panic` wakes helper loops so
/// all lanes finish joining before `body`'s panic is resumed.
#[cfg(feature = "rayon")]
fn run_in_place_scope_contained<L, B, C>(
    pool: &rayon::ThreadPool,
    lanes: usize,
    lane_fn: L,
    body: B,
    on_body_panic: C,
) where
    L: Fn(usize) + Sync,
    B: FnOnce(),
    C: FnOnce(),
{
    let mut body_panic: Option<Box<dyn std::any::Any + Send + 'static>> = None;
    let lane_fn_ref = &lane_fn;
    pool.in_place_scope(|scope| {
        for lane in 0..lanes {
            scope.spawn(move |_| {
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lane_fn_ref(lane)))
                {
                    dispose_panic_payload(payload);
                }
            });
        }
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            if let Err(hook_payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(on_body_panic))
            {
                dispose_panic_payload(hook_payload);
            }
            body_panic = Some(payload);
        }
    });
    if let Some(payload) = body_panic {
        std::panic::resume_unwind(payload);
    }
}

#[cfg(feature = "rayon")]
static WAVE2_REWARM_POOL_LEASE: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "rayon")]
struct Wave2RewarmPoolLease(&'static AtomicBool);

#[cfg(feature = "rayon")]
impl Drop for Wave2RewarmPoolLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(feature = "rayon")]
fn try_acquire_wave2_lease(lease_flag: &'static AtomicBool) -> Option<Wave2RewarmPoolLease> {
    lease_flag
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| Wave2RewarmPoolLease(lease_flag))
}

#[cfg(all(test, feature = "rayon"))]
fn try_acquire_pool_lease(
    lease_flag: &'static AtomicBool,
    pool: &'static rayon::ThreadPool,
) -> Option<(&'static rayon::ThreadPool, Wave2RewarmPoolLease)> {
    try_acquire_wave2_lease(lease_flag).map(|lease| (pool, lease))
}

/// Dedicated small thread pool for Wave-2 conflict re-warming so waiting/scanning never
/// occupies global Rayon workers needed by the concurrent merkleizer.
#[cfg(feature = "rayon")]
fn wave2_rewarm_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = wave2_pool_threads(ethrex_common::utils::effective_fast_cpus());
        match rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("warm-rewarm-{i}"))
            .build()
        {
            Ok(pool) => Some(pool),
            Err(err) => {
                warn_contained(|| {
                    ::tracing::warn!("Failed to create Wave-2 re-warm thread pool: {err}");
                });
                None
            }
        }
    })
    .as_ref()
}

/// Acquires exclusive ownership of [`wave2_rewarm_pool`] for one block's warming lifecycle so
/// concurrent block imports / parallel tests never stall inside `in_place_scope`.
#[cfg(feature = "rayon")]
fn try_acquire_wave2_rewarm_pool() -> Option<(&'static rayon::ThreadPool, Wave2RewarmPoolLease)> {
    let lease = try_acquire_wave2_lease(&WAVE2_REWARM_POOL_LEASE)?;
    let pool = wave2_rewarm_pool()?;
    Some((pool, lease))
}

/// Single plain OS thread for streaming receipt trie & logs-bloom hashing during block execution.
/// Using a plain thread parked on `mpsc::recv` instead of a 1-thread Rayon pool eliminates
/// Rayon's idle spin-wait loop while keeping single-threaded 8-way AVX2 SIMD Keccak isolated
/// from the global Rayon / merkleizer pools.
#[cfg(feature = "rayon")]
type ReceiptsHasherJob = Box<dyn FnOnce() + Send + 'static>;

#[cfg(feature = "rayon")]
fn receipts_hasher_queue() -> Option<&'static std::sync::mpsc::SyncSender<ReceiptsHasherJob>> {
    static QUEUE: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<ReceiptsHasherJob>>> =
        std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<ReceiptsHasherJob>(1);
            match std::thread::Builder::new()
                .name("receipts-hasher".to_string())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                        {
                            dispose_panic_payload(payload);
                        }
                    }
                }) {
                Ok(_) => Some(tx),
                Err(err) => {
                    warn_contained(|| {
                        ::tracing::warn!("Failed to spawn streaming receipts hasher thread: {err}");
                    });
                    None
                }
            }
        })
        .as_ref()
}

#[cfg(feature = "rayon")]
static RECEIPTS_HASHER_BUSY: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "rayon")]
struct ReceiptsHasherLease;

#[cfg(feature = "rayon")]
impl Drop for ReceiptsHasherLease {
    fn drop(&mut self) {
        RECEIPTS_HASHER_BUSY.store(false, Ordering::Release);
    }
}

#[cfg(feature = "rayon")]
type ReceiptBatch = Vec<(usize, Receipt, Option<Bloom>)>;

#[cfg(feature = "rayon")]
struct StreamingReceiptsHasher {
    tx: Option<std::sync::mpsc::Sender<ReceiptBatch>>,
    rx: std::sync::mpsc::Receiver<(Vec<Receipt>, H256, Bloom)>,
    batch: ReceiptBatch,
    aborted: Arc<AtomicBool>,
    finished: bool,
}

#[cfg(feature = "rayon")]
impl StreamingReceiptsHasher {
    const BATCH_SIZE: usize = 8;

    /// Claims the dedicated single-thread receipts hasher worker if idle; returns `None` when
    /// another block is concurrently streaming so independent imports fall back to batch hashing
    /// instead of blocking behind one another.
    fn try_start(capacity: usize) -> Option<Self> {
        let queue = receipts_hasher_queue()?;
        if RECEIPTS_HASHER_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        let lease = ReceiptsHasherLease;
        let (batch_tx, batch_rx) = std::sync::mpsc::channel::<ReceiptBatch>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<(Vec<Receipt>, H256, Bloom)>();
        let aborted = Arc::new(AtomicBool::new(false));
        let worker_aborted = aborted.clone();
        let job: ReceiptsHasherJob = Box::new(move || {
            let _lease = lease;
            let mut receipts = Vec::with_capacity(capacity);
            let mut builder = ReceiptsTrieBuilder::new();
            while let Ok(batch) = batch_rx.recv() {
                if worker_aborted.load(Ordering::Relaxed) {
                    return;
                }
                for (idx, receipt, precomputed_bloom) in batch {
                    builder.push(idx, &receipt, precomputed_bloom, &NativeCrypto);
                    receipts.push(receipt);
                }
            }
            if worker_aborted.load(Ordering::Relaxed) {
                return;
            }
            let (root, bloom) = builder.finish(&NativeCrypto);
            let _ = done_tx.send((receipts, root, bloom));
        });
        if queue.try_send(job).is_err() {
            return None;
        }
        Some(Self {
            tx: Some(batch_tx),
            rx: done_rx,
            batch: Vec::with_capacity(Self::BATCH_SIZE),
            aborted,
            finished: false,
        })
    }

    fn push(&mut self, idx: usize, receipt: Receipt, precomputed_bloom: Option<Bloom>) {
        self.batch.push((idx, receipt, precomputed_bloom));
        if self.batch.len() >= Self::BATCH_SIZE
            && let Some(tx) = self.tx.as_ref()
        {
            let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(Self::BATCH_SIZE));
            let _ = tx.send(batch);
        }
    }

    fn close_input(&mut self) {
        if let Some(tx) = self.tx.take()
            && !self.batch.is_empty()
        {
            let batch = std::mem::take(&mut self.batch);
            let _ = tx.send(batch);
        }
    }

    fn finish(mut self) -> Option<(Vec<Receipt>, H256, Bloom)> {
        self.close_input();
        self.finished = true;
        self.rx.recv().ok()
    }
}

#[cfg(feature = "rayon")]
impl Drop for StreamingReceiptsHasher {
    fn drop(&mut self) {
        if !self.finished {
            self.aborted.store(true, Ordering::Relaxed);
        }
        self.tx = None;
    }
}

/// If a discovery pass spends at least this long in EVM execution and finds fewer than
/// [`DISCOVERY_MIN_SLOW_PASS_MISSES`] new keys, exit discovery early and run directly.
#[cfg(feature = "rayon")]
const DISCOVERY_SLOW_PASS_MS: u64 = 2;

#[cfg(feature = "rayon")]
const DISCOVERY_MIN_SLOW_PASS_MISSES: usize = 8;

/// Most discovery passes a warming unit makes before it runs against the store as before.
#[cfg(feature = "rayon")]
const DISCOVERY_PASSES: usize = 16;

/// Gas a block's discovery passes (and in-flight read-ahead rounds) may use between them,
/// as a multiple of the block's gas limit.
#[cfg(feature = "rayon")]
const DISCOVERY_GAS_PER_BLOCK_GAS: u64 = 4;

/// Shared block-level gas budget for discovery passes and Tier-3 in-flight read-ahead.
/// Each pass reserves its unit's gas limit before running and settles back unused gas.
#[cfg(feature = "rayon")]
struct DiscoveryGas {
    left: AtomicU64,
    passes: AtomicU64,
    used: AtomicU64,
    refused: AtomicU64,
}

#[cfg(feature = "rayon")]
impl DiscoveryGas {
    fn new(block_gas_limit: u64) -> Self {
        Self {
            left: AtomicU64::new(
                block_gas_limit
                    .saturating_mul(DISCOVERY_GAS_PER_BLOCK_GAS)
                    .max(60_000_000),
            ),
            passes: AtomicU64::new(0),
            used: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    fn claim(&self, gas_limit: u64) -> bool {
        let claimed = self.take(gas_limit);
        let counter = if claimed { &self.passes } else { &self.refused };
        counter.fetch_add(1, Ordering::Relaxed);
        claimed
    }

    fn settle(&self, gas_limit: u64, gas_used: u64) {
        let used = gas_used.min(gas_limit);
        self.used.fetch_add(used, Ordering::Relaxed);
        self.give_back(gas_limit - used);
    }

    fn take(&self, gas_limit: u64) -> bool {
        // `AtomicU64::try_update` is not yet stabilized in `rust-toolchain.toml` (1.93.0).
        #[allow(deprecated)]
        self.left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(gas_limit)
            })
            .is_ok()
    }

    fn give_back(&self, gas: u64) {
        self.left.fetch_add(gas, Ordering::Relaxed);
    }
}

#[cfg(feature = "rayon")]
type WarmIoJob = Box<dyn FnOnce() + Send + 'static>;

/// Maximum queued best-effort background warming jobs before excess jobs are dropped.
#[cfg(feature = "rayon")]
const BACKGROUND_IO_QUEUE_CAP: usize = 32;

/// Maximum queued priority background warming jobs (e.g. deferred flat state cache updates)
/// kept isolated from speculative trie-prefetch bursts so carry is never starved or dropped.
#[cfg(feature = "rayon")]
const BACKGROUND_PRIORITY_QUEUE_CAP: usize = 16;

/// Maximum concurrent best-effort jobs (e.g. `prefetch_trie_nodes` sweeps) allowed in flight
/// across `warm-bg` workers so speculative trie I/O stays bounded without silently discarding
/// queued batches. Priority jobs (e.g. flat state cache updates) are never gated by this cap.
#[cfg(feature = "rayon")]
const BACKGROUND_IO_MAX_ACTIVE: usize = 2;

#[cfg(feature = "rayon")]
struct BestEffortJob {
    job: WarmIoJob,
    expired: Option<Arc<AtomicBool>>,
}

#[cfg(feature = "rayon")]
impl BestEffortJob {
    fn is_expired(&self) -> bool {
        self.expired
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

#[cfg(feature = "rayon")]
struct WarmIoQueues {
    priority: std::collections::VecDeque<WarmIoJob>,
    best_effort: std::collections::VecDeque<BestEffortJob>,
    /// Bounded overflow lane for single-dispatcher retries when `best_effort` is temporarily full;
    /// expired entries are pruned before admission and live entries are promoted into `best_effort`
    /// as soon as a worker pops a job.
    best_effort_retry: std::collections::VecDeque<BestEffortJob>,
    priority_cap: usize,
    best_effort_cap: usize,
    best_effort_active: usize,
    best_effort_max_active: usize,
}

#[cfg(feature = "rayon")]
struct WarmIoChannel {
    state: std::sync::Mutex<WarmIoQueues>,
    cvar: std::sync::Condvar,
}

#[cfg(feature = "rayon")]
struct BestEffortActiveGuard<'a>(&'a WarmIoChannel);

#[cfg(feature = "rayon")]
impl Drop for BestEffortActiveGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut q) = self.0.state.lock() {
            q.best_effort_active = q.best_effort_active.saturating_sub(1);
            self.0.cvar.notify_one();
        }
    }
}

#[cfg(feature = "rayon")]
impl WarmIoChannel {
    fn new(priority_cap: usize, best_effort_cap: usize, best_effort_max_active: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(WarmIoQueues {
                priority: std::collections::VecDeque::with_capacity(priority_cap),
                best_effort: std::collections::VecDeque::with_capacity(best_effort_cap),
                best_effort_retry: std::collections::VecDeque::new(),
                priority_cap,
                best_effort_cap,
                best_effort_active: 0,
                best_effort_max_active,
            }),
            cvar: std::sync::Condvar::new(),
        }
    }

    fn try_send(&self, job: WarmIoJob, priority: bool) -> bool {
        self.try_send_with_expiry(job, priority, None)
    }

    fn drop_job_contained(job: WarmIoJob) {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(job);
        })) {
            dispose_panic_payload(payload);
        }
    }

    fn try_send_with_expiry(
        &self,
        job: WarmIoJob,
        priority: bool,
        expired: Option<Arc<AtomicBool>>,
    ) -> bool {
        self.try_send_with_expiry_and_retry(job, priority, expired, false)
    }

    fn try_send_with_expiry_and_retry(
        &self,
        job: WarmIoJob,
        priority: bool,
        expired: Option<Arc<AtomicBool>>,
        allow_retry_lane: bool,
    ) -> bool {
        if !priority
            && expired
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            Self::drop_job_contained(job);
            return false;
        }
        // Declared before locking `self.state` so expired jobs (which may hold the last `Store`
        // clone) are always dropped after releasing the queue mutex.
        let mut dropped_expired: Vec<BestEffortJob> = Vec::new();
        let Ok(mut q) = self.state.lock() else {
            Self::drop_job_contained(job);
            return false;
        };
        let prune_expired = |queue: &mut std::collections::VecDeque<BestEffortJob>,
                             out: &mut Vec<BestEffortJob>| {
            let mut i = 0;
            while i < queue.len() {
                if queue.get(i).is_some_and(BestEffortJob::is_expired) {
                    if let Some(stale) = queue.remove(i) {
                        out.push(stale);
                    }
                } else {
                    i += 1;
                }
            }
        };
        let rejected_job: Option<WarmIoJob> = if priority {
            if q.priority.len() < q.priority_cap {
                q.priority.push_back(job);
                None
            } else {
                Some(job)
            }
        } else if q.best_effort_max_active == 0 {
            Some(job)
        } else {
            // Reclaim obsolete jobs from completed blocks before checking capacity so
            // stale trie sweeps never crowd out live prefetches.
            if q.best_effort.len() >= q.best_effort_cap {
                prune_expired(&mut q.best_effort, &mut dropped_expired);
            }
            if q.best_effort.len() < q.best_effort_cap {
                q.best_effort.push_back(BestEffortJob { job, expired });
                None
            } else if allow_retry_lane {
                if q.best_effort_retry.len() >= q.best_effort_cap {
                    prune_expired(&mut q.best_effort_retry, &mut dropped_expired);
                }
                if q.best_effort_retry.len() < q.best_effort_cap {
                    q.best_effort_retry
                        .push_back(BestEffortJob { job, expired });
                    None
                } else {
                    Some(job)
                }
            } else {
                Some(job)
            }
        };
        let pushed = rejected_job.is_none();
        if pushed {
            self.cvar.notify_one();
        }
        drop(q);
        if let Some(job) = rejected_job {
            Self::drop_job_contained(job);
        }
        Self::drop_expired_jobs(&mut dropped_expired);
        pushed
    }

    fn drop_expired_jobs(jobs: &mut Vec<BestEffortJob>) {
        for stale in jobs.drain(..) {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    drop(stale);
                }))
            {
                dispose_panic_payload(payload);
            }
        }
    }

    fn recv(&self) -> Option<(WarmIoJob, Option<BestEffortActiveGuard<'_>>)> {
        let mut dropped_expired: Vec<BestEffortJob> = Vec::new();
        let mut q = self.state.lock().ok()?;
        loop {
            if let Some(job) = q.priority.pop_front() {
                drop(q);
                Self::drop_expired_jobs(&mut dropped_expired);
                return Some((job, None));
            }
            while q.best_effort.front().is_some_and(BestEffortJob::is_expired) {
                if let Some(stale) = q.best_effort.pop_front() {
                    dropped_expired.push(stale);
                }
            }
            while q.best_effort.len() < q.best_effort_cap
                && let Some(retry_entry) = q.best_effort_retry.pop_front()
            {
                if retry_entry.is_expired() {
                    dropped_expired.push(retry_entry);
                } else {
                    q.best_effort.push_back(retry_entry);
                }
            }
            if q.best_effort_active < q.best_effort_max_active
                && let Some(entry) = q.best_effort.pop_front()
            {
                // Promote a live retry-lane dispatcher immediately now that a slot opened.
                while q.best_effort.len() < q.best_effort_cap
                    && let Some(retry_entry) = q.best_effort_retry.pop_front()
                {
                    if retry_entry.is_expired() {
                        dropped_expired.push(retry_entry);
                    } else {
                        q.best_effort.push_back(retry_entry);
                    }
                }
                q.best_effort_active += 1;
                // Construct the active-slot guard before dropping expired closures so even an
                // unexpected unwind could never leak a `best_effort_active` slot.
                let active_guard = BestEffortActiveGuard(self);
                drop(q);
                Self::drop_expired_jobs(&mut dropped_expired);
                return Some((entry.job, Some(active_guard)));
            }
            if !dropped_expired.is_empty() {
                // Drop expired jobs outside the lock before sleeping on `cvar`.
                drop(q);
                Self::drop_expired_jobs(&mut dropped_expired);
                q = self.state.lock().ok()?;
                continue;
            }
            q = self.cvar.wait(q).ok()?;
        }
    }
}

/// Eagerly initializes the streaming receipts hasher OS thread so it is spawned with the
/// process's default affinity mask before any per-block P-core affinity guard narrows the
/// calling thread.
#[cfg(feature = "rayon")]
pub fn init_receipts_hasher() {
    let _ = receipts_hasher_queue();
}

/// Plain threads sleeping on a bounded two-lane queue (priority before best-effort), rather than
/// a rayon pool: idle rayon workers spin looking for work and would take cores from execution.
#[cfg(feature = "rayon")]
fn spawn_io_threads(
    name: &str,
    count: usize,
    priority_cap: usize,
    best_effort_cap: usize,
    best_effort_max_active: usize,
) -> Option<Arc<WarmIoChannel>> {
    let channel = Arc::new(WarmIoChannel::new(
        priority_cap,
        best_effort_cap,
        best_effort_max_active,
    ));
    let mut started = 0usize;
    for i in 0..count {
        let channel = channel.clone();
        if std::thread::Builder::new()
            .name(format!("{name}-{i}"))
            .spawn(move || {
                while let Some((job, _active_guard)) = channel.recv() {
                    // A failed read only leaves a key cold; contain any panic payload (including
                    // panicking destructors) so the worker thread stays alive.
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                    {
                        dispose_panic_payload(payload);
                    }
                }
            })
            .is_ok()
        {
            started += 1;
        }
    }
    // Keep the pool even on partial spawn failure so already-started threads stay reachable,
    // and size `best_effort_max_active` from the workers that actually started so at least one
    // worker always stays reserved for priority flat state cache jobs (disabling best-effort work
    // if only a single worker could be spawned).
    if started == 0 {
        None
    } else {
        let effective_max_active = best_effort_max_active.min(started.saturating_sub(1));
        if let Ok(mut q) = channel.state.lock() {
            q.best_effort_max_active = effective_max_active;
        }
        Some(channel)
    }
}

/// Threads for best-effort background warming (trie paths, deferred carry). Kept minimal since
/// deferred carry runs at most one worker per block and trie-path batches dispatch directly onto
/// the shared `shard-read` pool (which registers for RocksDB `io_uring` when enabled).
#[cfg(feature = "rayon")]
const BACKGROUND_IO_THREADS: usize = 4;

#[cfg(feature = "rayon")]
fn background_io_threads(fast_cpus: usize) -> usize {
    (fast_cpus / 4).clamp(2, BACKGROUND_IO_THREADS)
}

#[cfg(feature = "rayon")]
fn background_io_queue() -> Option<&'static Arc<WarmIoChannel>> {
    static QUEUE: std::sync::OnceLock<Option<Arc<WarmIoChannel>>> = std::sync::OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let threads = background_io_threads(ethrex_common::utils::effective_fast_cpus());
            // Reserve at least one `warm-bg` worker for priority flat state cache jobs so
            // in-flight best-effort trie sweeps cannot occupy every worker on smaller hosts.
            let best_effort_max_active = BACKGROUND_IO_MAX_ACTIVE
                .min(threads.saturating_sub(1))
                .max(1);
            spawn_io_threads(
                "warm-bg",
                threads,
                BACKGROUND_PRIORITY_QUEUE_CAP,
                BACKGROUND_IO_QUEUE_CAP,
                best_effort_max_active,
            )
        })
        .as_ref()
}

/// Runs `task` on the priority lane of the bounded background warming threads (always drained
/// before best-effort trie-prefetch jobs, with its own dedicated queue capacity). Used for
/// deferred flat state cache updates so speculative trie-warm bursts never starve or drop them.
#[cfg(feature = "rayon")]
pub fn spawn_warm_priority(task: impl FnOnce() + Send + 'static) -> bool {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue() {
        queue.try_send(job, true)
    } else {
        WarmIoChannel::drop_job_contained(job);
        false
    }
}

/// Like [`spawn_warm_io_expiring`], also admitting the job into the bounded retry lane if the
/// primary best-effort queue is temporarily full so a single-dispatcher batch automatically
/// resumes as soon as capacity frees up while `expired` remains `false`.
#[cfg(feature = "rayon")]
pub fn spawn_warm_io_expiring_retriable(
    expired: Arc<AtomicBool>,
    task: impl FnOnce() + Send + 'static,
) -> bool {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue() {
        queue.try_send_with_expiry_and_retry(job, false, Some(expired), true)
    } else {
        WarmIoChannel::drop_job_contained(job);
        false
    }
}

/// Like [`spawn_warm_io`], attaching an `expired` flag visible to the queue so jobs from
/// completed blocks are pruned before rejecting new work or occupying a best-effort worker slot.
#[cfg(feature = "rayon")]
pub fn spawn_warm_io_expiring(
    expired: Arc<AtomicBool>,
    task: impl FnOnce() + Send + 'static,
) -> bool {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue() {
        queue.try_send_with_expiry(job, false, Some(expired))
    } else {
        WarmIoChannel::drop_job_contained(job);
        false
    }
}

/// Runs `task` on the best-effort lane of the bounded background warming I/O threads without
/// waiting for it: for best-effort cache warming whose result nobody waits on, such as reading
/// the trie paths a block will write. Returns `false` (dropping `task`) if the queue is saturated
/// so bursts cannot accumulate unbounded memory.
#[cfg(feature = "rayon")]
pub fn spawn_warm_io(task: impl FnOnce() + Send + 'static) -> bool {
    let job: WarmIoJob = Box::new(task);
    if let Some(queue) = background_io_queue() {
        queue.try_send(job, false)
    } else {
        WarmIoChannel::drop_job_contained(job);
        false
    }
}

/// Messages sent to [`WarmWritesSink`] during Wave-1 discovery: batched speculative writes
/// per finished unit, followed by an explicit [`WarmWritesEvent::Flush`] once Wave-1 ends
/// (before waiting for Tier-3 read-ahead or Wave-2) so partial batches still prefetch ahead of
/// execution.
#[cfg(feature = "rayon")]
pub enum WarmWritesEvent {
    Batch {
        slots: Vec<(Address, H256)>,
        accounts: Vec<Address>,
    },
    /// Weak dirty-key handles returned by `PrewarmedTxMap::insert_returning_dirty`,
    /// delivered directly to the inter-slot prewarmer so coverage marking never locks
    /// `PrewarmedTxMap::inner` and never retains summaries outside the map's byte budget.
    CapturedDirty(Vec<std::sync::Weak<PrewarmDirtyKeys>>),
    Flush,
}

/// Receiver for speculative dirty trie-path writes emitted by warming units, plus a lock-free
/// remaining `(slots, accounts)` budget query so producers stop scanning as soon as the sink is
/// saturated.
#[cfg(feature = "rayon")]
pub trait WarmWritesSink: Sync {
    fn on_event(&self, event: WarmWritesEvent);

    /// Approximate remaining `(slots, accounts)` capacity before the sink is saturated.
    /// Producers skip dirty-key extraction completely when both are `0`.
    fn remaining_budget(&self) -> (usize, usize) {
        (usize::MAX, usize::MAX)
    }
}

#[cfg(feature = "rayon")]
impl<F: Fn(WarmWritesEvent) + Sync> WarmWritesSink for F {
    fn on_event(&self, event: WarmWritesEvent) {
        (self)(event);
    }
}

/// Minimum fast CPU count required to keep speculative trie-path prefetch active during
/// execution on a warm flat-KV store (`!cold`). High-core servers (`>= 24` fast CPUs) have
/// idle cores to overlap trie-node warming with execution without slowing Core 0 or Wave-1/2,
/// whereas `<= 16`-CPU hosts (`nuc6t`, `s6`, `ccd16`) avoid background CPU theft by restricting
/// mid-execution trie prefetch to `cold` stores (while still benefiting from idle-slot mempool
/// trie warming in `prewarm.rs`).
#[cfg(feature = "rayon")]
const WARM_STORE_TRIE_PREFETCH_MIN_FAST_CPUS: usize = 24;

#[cfg(feature = "rayon")]
#[inline]
fn warm_store_trie_prefetch_enabled(fast_cpus: usize) -> bool {
    fast_cpus >= WARM_STORE_TRIE_PREFETCH_MIN_FAST_CPUS
}

/// Whether in-block speculative trie-path prefetch should run on the current host and store
/// warmth (`cold` store or `>= 24` fast CPUs). Shared by `warm_block` and prewarm-seeded
/// fallback collection so `<= 16`-CPU warm hosts never queue mid-execution trie sweeps.
#[cfg(feature = "rayon")]
pub fn should_speculative_trie_prefetch() -> bool {
    store_reads_are_cold()
        || warm_store_trie_prefetch_enabled(ethrex_common::utils::effective_fast_cpus())
}

/// Maximum total accounts + storage entries inspected in a single speculative dirty-key extraction
/// pass so a huge read-heavy or unchanged-slot account cannot keep workers scanning after little
/// or no new trie work qualifies.
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_WRITE_VISITS: usize = 8_192;

/// Streams changed storage slots and accounts from `db` into `sink` in bounded candidate chunks
/// (`<= 64` slots / `<= 32` accounts per chunk, or smaller when `sink.remaining_budget()` is
/// tighter), re-reading `sink.remaining_budget()` after every chunk so duplicates discarded by the
/// sink never waste remaining capacity. Still strictly caps total inspected entries via `visited`
/// up to [`MAX_SPECULATIVE_WRITE_VISITS`] and polls `should_stop`. Returns `true` iff at least one
/// non-empty batch was emitted to `sink`.
#[cfg(feature = "rayon")]
fn stream_speculative_writes_to_sink(
    db: &GeneralizedDatabase,
    sink: &dyn WarmWritesSink,
    visited: &mut usize,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    const CHUNK_SLOTS: usize = 64;
    const CHUNK_ACCOUNTS: usize = 32;
    let (mut rem_slots, mut rem_accounts) = sink.remaining_budget();
    if (rem_slots == 0 && rem_accounts == 0)
        || *visited >= MAX_SPECULATIVE_WRITE_VISITS
        || should_stop()
    {
        return false;
    }
    let mut slots = Vec::new();
    let mut accounts = Vec::new();
    let mut emitted_any = false;
    let flush = |slots: &mut Vec<(Address, H256)>,
                 accounts: &mut Vec<Address>,
                 rem_slots: &mut usize,
                 rem_accounts: &mut usize,
                 emitted_any: &mut bool| {
        if !slots.is_empty() || !accounts.is_empty() {
            *emitted_any = true;
            sink.on_event(WarmWritesEvent::Batch {
                slots: std::mem::take(slots),
                accounts: std::mem::take(accounts),
            });
            let (rs, ra) = sink.remaining_budget();
            *rem_slots = rs;
            *rem_accounts = ra;
        }
    };
    for (acct_idx, (address, account)) in db.current_accounts_state.iter().enumerate() {
        if acct_idx & 15 == 0 {
            if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                break;
            }
            let (rs, ra) = sink.remaining_budget();
            rem_slots = rs;
            rem_accounts = ra;
        }
        if (rem_slots == 0 && rem_accounts == 0) || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
            break;
        }
        *visited += 1;
        if account.is_unmodified() {
            continue;
        }
        let initial = db.initial_accounts_state.get(address);
        let info_changed = initial.is_none_or(|initial| {
            initial.info.balance != account.info.balance
                || initial.info.nonce != account.info.nonce
                || initial.info.code_hash != account.info.code_hash
        });
        let status_removed = matches!(
            account.status,
            AccountStatus::Destroyed | AccountStatus::DestroyedModified
        );
        let mut any_slot_written = false;
        let mut slot_iter = account.storage.iter();
        let mut slot_idx = 0usize;
        while rem_slots > 0 {
            if slot_idx & 63 == 0 {
                if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    if rem_accounts > 0 && (info_changed || status_removed || any_slot_written) {
                        accounts.push(*address);
                    }
                    if !should_stop() {
                        flush(
                            &mut slots,
                            &mut accounts,
                            &mut rem_slots,
                            &mut rem_accounts,
                            &mut emitted_any,
                        );
                    }
                    return emitted_any;
                }
                let (rs, ra) = sink.remaining_budget();
                rem_slots = rs;
                rem_accounts = ra;
                if rem_slots == 0 {
                    // Refresh BEFORE advancing `slot_iter` so the next slot stays available for
                    // the account-only scan below.
                    break;
                }
            }
            let Some((key, value)) = slot_iter.next() else {
                break;
            };
            slot_idx += 1;
            *visited += 1;
            if *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                if rem_accounts > 0 && (info_changed || status_removed || any_slot_written) {
                    accounts.push(*address);
                }
                if !should_stop() {
                    flush(
                        &mut slots,
                        &mut accounts,
                        &mut rem_slots,
                        &mut rem_accounts,
                        &mut emitted_any,
                    );
                }
                return emitted_any;
            }
            if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                any_slot_written = true;
                slots.push((*address, *key));
                if slots.len() >= rem_slots.min(CHUNK_SLOTS) {
                    flush(
                        &mut slots,
                        &mut accounts,
                        &mut rem_slots,
                        &mut rem_accounts,
                        &mut emitted_any,
                    );
                }
            }
        }
        if !any_slot_written && rem_accounts > 0 && !(info_changed || status_removed) {
            for (key, value) in slot_iter {
                if slot_idx & 63 == 0 {
                    if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                        if !should_stop() {
                            flush(
                                &mut slots,
                                &mut accounts,
                                &mut rem_slots,
                                &mut rem_accounts,
                                &mut emitted_any,
                            );
                        }
                        return emitted_any;
                    }
                    let (rs, ra) = sink.remaining_budget();
                    rem_slots = rs;
                    rem_accounts = ra;
                    if rem_accounts == 0 {
                        break;
                    }
                }
                slot_idx += 1;
                *visited += 1;
                if *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    if !should_stop() {
                        flush(
                            &mut slots,
                            &mut accounts,
                            &mut rem_slots,
                            &mut rem_accounts,
                            &mut emitted_any,
                        );
                    }
                    return emitted_any;
                }
                if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                    any_slot_written = true;
                    break;
                }
            }
        }
        if rem_accounts > 0 && (info_changed || status_removed || any_slot_written) {
            accounts.push(*address);
            if accounts.len() >= rem_accounts.min(CHUNK_ACCOUNTS) {
                flush(
                    &mut slots,
                    &mut accounts,
                    &mut rem_slots,
                    &mut rem_accounts,
                    &mut emitted_any,
                );
            }
        }
    }
    if !should_stop() {
        flush(
            &mut slots,
            &mut accounts,
            &mut rem_slots,
            &mut rem_accounts,
            &mut emitted_any,
        );
    }
    emitted_any
}

/// The slots and accounts whose values a warming run changed from the parent state, dynamically
/// re-reading the sink's lock-free `remaining_budget` at checkpoints, capping total visited
/// entries via a shared `visited` counter up to [`MAX_SPECULATIVE_WRITE_VISITS`], checking
/// metadata/deletion changes before entering an account-only storage scan, and polling
/// `should_stop` during extraction.
#[cfg(all(test, feature = "rayon"))]
fn speculative_writes_capped_with_visits(
    db: &GeneralizedDatabase,
    remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
    visited: &mut usize,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (Vec<(Address, H256)>, Vec<Address>) {
    let (mut max_slots, mut max_accounts) = remaining_budget();
    if (max_slots == 0 && max_accounts == 0)
        || *visited >= MAX_SPECULATIVE_WRITE_VISITS
        || should_stop()
    {
        return (Vec::new(), Vec::new());
    }
    let mut slots = Vec::new();
    let mut accounts = Vec::new();
    for (acct_idx, (address, account)) in db.current_accounts_state.iter().enumerate() {
        if acct_idx & 15 == 0 {
            if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                break;
            }
            let (rs, ra) = remaining_budget();
            max_slots = max_slots.min(rs);
            max_accounts = max_accounts.min(ra);
        }
        if (slots.len() >= max_slots && accounts.len() >= max_accounts)
            || *visited >= MAX_SPECULATIVE_WRITE_VISITS
        {
            break;
        }
        *visited += 1;
        if account.is_unmodified() {
            continue;
        }
        let initial = db.initial_accounts_state.get(address);
        let info_changed = initial.is_none_or(|initial| {
            initial.info.balance != account.info.balance
                || initial.info.nonce != account.info.nonce
                || initial.info.code_hash != account.info.code_hash
        });
        let status_removed = matches!(
            account.status,
            AccountStatus::Destroyed | AccountStatus::DestroyedModified
        );
        let mut any_slot_written = false;
        let mut slot_iter = account.storage.iter();
        let mut slot_idx = 0usize;
        if slots.len() < max_slots {
            for (key, value) in &mut slot_iter {
                if slot_idx & 63 == 0 {
                    if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                        if accounts.len() < max_accounts
                            && (info_changed || status_removed || any_slot_written)
                        {
                            accounts.push(*address);
                        }
                        return (slots, accounts);
                    }
                    let (rs, ra) = remaining_budget();
                    max_slots = max_slots.min(rs);
                    max_accounts = max_accounts.min(ra);
                    if slots.len() >= max_slots {
                        break;
                    }
                }
                slot_idx += 1;
                *visited += 1;
                if *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    if accounts.len() < max_accounts
                        && (info_changed || status_removed || any_slot_written)
                    {
                        accounts.push(*address);
                    }
                    return (slots, accounts);
                }
                if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                    any_slot_written = true;
                    slots.push((*address, *key));
                    if slots.len() >= max_slots {
                        break;
                    }
                }
            }
        }
        if !any_slot_written && accounts.len() < max_accounts && !(info_changed || status_removed) {
            // Continue scanning remaining slots in account-only mode (including if the slot
            // budget filled concurrently mid-loop above) until the first changed slot establishes
            // that this account changed.
            for (key, value) in slot_iter {
                if slot_idx & 63 == 0 {
                    if should_stop() || *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                        return (slots, accounts);
                    }
                    let (rs, ra) = remaining_budget();
                    max_slots = max_slots.min(rs);
                    max_accounts = max_accounts.min(ra);
                    if accounts.len() >= max_accounts {
                        break;
                    }
                }
                slot_idx += 1;
                *visited += 1;
                if *visited >= MAX_SPECULATIVE_WRITE_VISITS {
                    return (slots, accounts);
                }
                if initial.and_then(|initial| initial.storage.get(key)) != Some(value) {
                    any_slot_written = true;
                    break;
                }
            }
        }
        if accounts.len() < max_accounts && (info_changed || status_removed || any_slot_written) {
            accounts.push(*address);
        }
    }
    (slots, accounts)
}

#[cfg(all(test, feature = "rayon"))]
fn speculative_writes_capped(
    db: &GeneralizedDatabase,
    remaining_budget: &(dyn Fn() -> (usize, usize) + Sync),
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (Vec<(Address, H256)>, Vec<Address>) {
    let mut visited = 0usize;
    speculative_writes_capped_with_visits(db, remaining_budget, &mut visited, should_stop)
}

#[cfg(all(test, feature = "rayon"))]
fn speculative_writes(db: &GeneralizedDatabase) -> (Vec<(Address, H256)>, Vec<Address>) {
    speculative_writes_capped(db, &|| (usize::MAX, usize::MAX), &|| false)
}

/// Read time above which a read is taken to have gone to the disk rather than to memory
/// for the global cold-store EWMA. Kept at 120 µs so warm page-cache decompression / lock
/// contention never falsely trips full-block cold discovery; genuinely cold monster txs on a
/// warm store are caught on-demand by [`ReadAhead`].
#[cfg(feature = "rayon")]
const DISK_READ_NANOS: u128 = 120_000;

/// Per-read threshold for Tier-3 in-flight [`ReadAhead`] on Core 0. Lower than
/// [`DISK_READ_NANOS`] (45 µs) so cold point reads on fast Gen4/Gen5 NVMe (45–100 µs)
/// still trigger read-ahead after `READ_AHEAD_TRIGGER` slow uncached reads within a single
/// transaction, without affecting the global cold-store discovery EWMA.
#[cfg(feature = "rayon")]
const READ_AHEAD_SLOW_READ_NANOS: u128 = 45_000;

/// Share of disk reads above which warming runs discovery passes.
#[cfg(feature = "rayon")]
const COLD_STORE_SHARE_PPM: u64 = 250_000;

/// Maximum EWMA steps applied by a single representative batch or zero-miss probe so one
/// scheduling hiccup or cold batch cannot swing the global classifier in a single shot.
#[cfg(feature = "rayon")]
const MAX_CLASSIFIER_STEPS_PER_SAMPLE: usize = 4;

/// Maximum global EWMA steps contributed by any single block so one outlier block cannot
/// flip the classifier on its own.
#[cfg(feature = "rayon")]
const MAX_CLASSIFIER_STEPS_PER_BLOCK: usize = 24;

/// Maximum EWMA steps static prefetch may claim within a block.
#[cfg(feature = "rayon")]
const MAX_STATIC_CLASSIFIER_STEPS_PER_BLOCK: usize = 8;

/// Reserved EWMA steps for block-wide Core-0 ordinary execution store reads so cached
/// lightweight probes cannot veto cold reads on unprobed transactions.
#[cfg(feature = "rayon")]
const MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK: usize = 4;

/// Distinct blocks above [`COLD_STORE_SHARE_PPM`] required to re-enter cold discovery after
/// the node has already warmed up (cold start begins in cold mode directly).
#[cfg(feature = "rayon")]
const COLD_REENTRY_BLOCKS: u8 = 2;

/// Keys of one kind a discovery fetch reads in one batched call. Large enough to engage
/// multi-shard parallel RocksDB `multi_get` (`KEYS_PER_SHARD = 256`, up to 16 shards per
/// chunk) while still checking [`WarmingStore`] cancellation between chunks so an aborted
/// fetch stops promptly.
#[cfg(feature = "rayon")]
const FETCH_CHUNK_KEYS: usize = 4096;

#[cfg(feature = "rayon")]
struct ColdModeTransitionState {
    cold_evidence_blocks: u8,
    last_evidence_block: u64,
}

/// Process-wide cold-store classifier deciding whether warming should run full-block discovery
/// passes + static prefetch (`cold == true`) or warm-store direct execution (`cold == false`).
///
/// Starts in cold mode (`disk_share_ppm = 1_000_000`) to preserve fast cold-start warming.
/// Once warm, only bounded representative probes (including completed zero-miss cache hits, never
/// Tier-3 outlier read-ahead) vote in the EWMA, and re-entering cold mode requires sustained
/// evidence across [`COLD_REENTRY_BLOCKS`] distinct blocks.
#[cfg(feature = "rayon")]
struct ColdStoreClassifier {
    disk_share_ppm: std::sync::atomic::AtomicU64,
    cold_mode: AtomicBool,
    transition: std::sync::Mutex<ColdModeTransitionState>,
}

#[cfg(feature = "rayon")]
impl ColdStoreClassifier {
    const fn new() -> Self {
        Self {
            disk_share_ppm: std::sync::atomic::AtomicU64::new(1_000_000),
            cold_mode: AtomicBool::new(true),
            transition: std::sync::Mutex::new(ColdModeTransitionState {
                cold_evidence_blocks: 0,
                last_evidence_block: u64::MAX,
            }),
        }
    }

    fn is_cold(&self) -> bool {
        self.cold_mode.load(Ordering::Relaxed)
    }

    fn disk_share_ppm(&self) -> u64 {
        self.disk_share_ppm.load(Ordering::Relaxed)
    }

    fn block_sampler(&self, block_number: u64) -> BlockReadSampler<'_> {
        BlockReadSampler {
            classifier: self,
            block_number,
            discovery_disk_weight: AtomicU64::new(0),
            discovery_warm_weight: AtomicU64::new(0),
            static_disk_weight: AtomicU64::new(0),
            static_warm_weight: AtomicU64::new(0),
            execution_disk_reads: AtomicU64::new(0),
            execution_total_reads: AtomicU64::new(0),
            wave1_disk_reads: AtomicU64::new(0),
            wave1_total_reads: AtomicU64::new(0),
            saw_disk_read: AtomicBool::new(false),
            zero_miss_warm_steps: AtomicUsize::new(0),
            zero_miss_probes: AtomicUsize::new(0),
        }
    }

    fn step_ewma(mut share: u64, target_ppm: u64, steps: usize) -> u64 {
        let target_ppm = target_ppm.min(1_000_000);
        for _ in 0..steps {
            // Round every nonzero step toward `target_ppm` so integer truncation never creates
            // a dead band around `COLD_STORE_SHARE_PPM`.
            if target_ppm > share {
                let delta = (target_ppm - share).div_ceil(64);
                share = (share + delta).min(target_ppm);
            } else if share > target_ppm {
                let delta = (share - target_ppm).div_ceil(64);
                share = share.saturating_sub(delta).max(target_ppm);
            }
        }
        share
    }

    /// Commits a block's EWMA update and evaluates mode transitions under a single lock so
    /// concurrent block imports cannot interleave an EWMA bump with another block's transition check.
    #[cfg(test)]
    fn commit_block(
        &self,
        block_number: u64,
        target_ppm: u64,
        total_steps: usize,
        disk_steps: usize,
        warm_steps: usize,
    ) {
        self.commit_block_with_overrides(
            block_number,
            (target_ppm, total_steps),
            &[],
            disk_steps,
            warm_steps,
        );
    }

    /// Commits a block's EWMA update under a single lock, taking the pointwise maximum post-update
    /// share across the combined `primary` candidate and any cold execution/Wave-1 `overrides`.
    /// Because each candidate is monotone non-decreasing in disk reads, their pointwise maximum
    /// stays strictly monotonic across the `COLD_STORE_SHARE_PPM` threshold while preventing warm
    /// discovery samples from diluting or amplifying cold execution overrides.
    fn commit_block_with_overrides(
        &self,
        block_number: u64,
        primary: (u64, usize),
        overrides: &[(u64, usize)],
        disk_steps: usize,
        warm_steps: usize,
    ) {
        if primary.1 == 0 || disk_steps + warm_steps == 0 {
            return;
        }
        let Ok(mut state) = self.transition.lock() else {
            return;
        };
        let prev_share = self.disk_share_ppm.load(Ordering::Relaxed);
        let mut target_ppm = primary.0.min(1_000_000);
        let mut share = Self::step_ewma(prev_share, target_ppm, primary.1);
        for &(cand_target, cand_steps) in overrides {
            if cand_steps == 0 {
                continue;
            }
            let cand_target = cand_target.min(1_000_000);
            let cand_share = Self::step_ewma(prev_share, cand_target, cand_steps);
            if cand_share > share || (cand_share == share && cand_target > target_ppm) {
                share = cand_share;
                target_ppm = cand_target;
            }
        }
        self.disk_share_ppm.store(share, Ordering::Relaxed);
        if self.cold_mode.load(Ordering::Relaxed) {
            if share <= COLD_STORE_SHARE_PPM {
                self.cold_mode.store(false, Ordering::Release);
                state.cold_evidence_blocks = 0;
                state.last_evidence_block = u64::MAX;
            }
        } else if share > COLD_STORE_SHARE_PPM
            && target_ppm > COLD_STORE_SHARE_PPM
            && disk_steps > 0
        {
            if state.last_evidence_block != block_number {
                state.last_evidence_block = block_number;
                state.cold_evidence_blocks = state.cold_evidence_blocks.saturating_add(1);
                if state.cold_evidence_blocks >= COLD_REENTRY_BLOCKS {
                    self.cold_mode.store(true, Ordering::Release);
                }
            }
        } else {
            state.cold_evidence_blocks = 0;
            state.last_evidence_block = u64::MAX;
        }
    }
}

/// Fixed-point scale for per-batch classifier weights (1,000,000 units per EWMA step) so
/// capping a batch's step weight to [`MAX_CLASSIFIER_STEPS_PER_SAMPLE`] preserves its exact
/// fractional disk ratio without integer truncation around `COLD_STORE_SHARE_PPM`.
#[cfg(feature = "rayon")]
const CLASSIFIER_WEIGHT_SCALE: u64 = 1_000_000;

/// Public handle for sharing a per-block cold-store classifier sampler between sequential
/// execution and [`LEVM::warm_block`] when speculative transaction reuse (`WarmedTxs`) is
/// disabled (e.g. Amsterdam blocks with `--no-bal-prefetch --no-bal-parallel-exec`).
#[cfg(feature = "rayon")]
pub struct ColdBlockSampler(BlockReadSampler<'static>);

#[cfg(feature = "rayon")]
impl ColdBlockSampler {
    pub fn new(block_number: u64) -> Self {
        Self(COLD_STORE.block_sampler(block_number))
    }

    pub fn record_execution_reads(&self, disk_reads: u64, total_reads: u64) {
        self.0.record_execution_reads(disk_reads, total_reads);
    }

    pub fn finish(&self) {
        self.0.finish();
    }
}

/// Per-block whole-block sampler feeding representative probe timings, Core-0 store reads,
/// and cache-hit confirmations into [`ColdStoreClassifier`].
///
/// Accumulates clamped per-batch fixed-point weights across the entire block per source
/// (`discovery`, `static`, `execution`) and commits a single order-independent EWMA update in
/// [`Self::finish`] so early fast batches cannot exhaust a source's quota and hide later disk reads.
#[cfg(feature = "rayon")]
struct BlockReadSampler<'a> {
    classifier: &'a ColdStoreClassifier,
    block_number: u64,
    discovery_disk_weight: AtomicU64,
    discovery_warm_weight: AtomicU64,
    static_disk_weight: AtomicU64,
    static_warm_weight: AtomicU64,
    execution_disk_reads: AtomicU64,
    execution_total_reads: AtomicU64,
    wave1_disk_reads: AtomicU64,
    wave1_total_reads: AtomicU64,
    /// Set whenever any timed batch crosses the disk threshold or Core-0 / ordinary Wave-1
    /// execution records any disk reads, suppressing deferred zero-miss cache-hit votes.
    saw_disk_read: AtomicBool,
    /// Deferred warm steps from completed zero-miss discovery probes, applied in [`Self::finish`]
    /// only when the block observed zero measured disk reads (so later sender groups hitting keys
    /// just fetched from disk earlier in the same block never override measured disk reads).
    zero_miss_warm_steps: AtomicUsize,
    zero_miss_probes: AtomicUsize,
}

#[cfg(feature = "rayon")]
impl BlockReadSampler<'_> {
    fn record_counts_into(
        &self,
        disk_counter: &AtomicU64,
        warm_counter: &AtomicU64,
        counts: ethrex_common::utils::backend_read_metrics::BatchReadCounts,
    ) {
        let total = counts.total();
        if total == 0 {
            return;
        }
        let weight = total.min(MAX_CLASSIFIER_STEPS_PER_SAMPLE) as u64;
        let scaled_total = weight.saturating_mul(CLASSIFIER_WEIGHT_SCALE);
        let disk_weight = if counts.disk == 0 {
            0
        } else {
            self.saw_disk_read.store(true, Ordering::Relaxed);
            ((counts.disk as u128).saturating_mul(scaled_total as u128) / (total as u128)).max(1)
                as u64
        };
        let warm_weight = scaled_total.saturating_sub(disk_weight);
        if disk_weight > 0 {
            disk_counter.fetch_add(disk_weight, Ordering::Relaxed);
        }
        if warm_weight > 0 {
            warm_counter.fetch_add(warm_weight, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    fn record_batch(&self, elapsed: std::time::Duration, count: usize) {
        self.record_batch_counts(
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(elapsed, count),
        );
    }

    fn record_batch_counts(
        &self,
        counts: ethrex_common::utils::backend_read_metrics::BatchReadCounts,
    ) {
        self.record_counts_into(
            &self.discovery_disk_weight,
            &self.discovery_warm_weight,
            counts,
        );
    }

    #[cfg(test)]
    fn record_static_batch(&self, elapsed: std::time::Duration, count: usize) {
        self.record_static_counts(
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(elapsed, count),
        );
    }

    fn record_static_counts(
        &self,
        counts: ethrex_common::utils::backend_read_metrics::BatchReadCounts,
    ) {
        self.record_counts_into(&self.static_disk_weight, &self.static_warm_weight, counts);
    }

    fn record_warm_probe(&self, observed_reads: usize) {
        if observed_reads == 0 {
            return;
        }
        self.zero_miss_probes.fetch_add(1, Ordering::Relaxed);
        let add = observed_reads.min(MAX_CLASSIFIER_STEPS_PER_SAMPLE);
        // Defer applying zero-miss cache-hit votes until `finish()` so same-block cache fills
        // from earlier sender groups cannot override measured disk reads from the same block.
        let cap = MAX_CLASSIFIER_STEPS_PER_BLOCK
            - MAX_STATIC_CLASSIFIER_STEPS_PER_BLOCK
            - MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK;
        #[allow(deprecated)]
        let _ =
            self.zero_miss_warm_steps
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    let next = cur.saturating_add(add).min(cap);
                    (next > cur).then_some(next)
                });
    }

    /// Block-wide sample from Core-0's ordinary store reads, using its own reserved quota so
    /// cached lightweight probes cannot veto cold reads occurring on unprobed transactions.
    fn record_execution_reads(&self, disk_reads: u64, total_reads: u64) {
        if disk_reads > 0 {
            self.saw_disk_read.store(true, Ordering::Relaxed);
        }
        if total_reads == 0 {
            return;
        }
        self.execution_disk_reads
            .fetch_add(disk_reads.min(total_reads), Ordering::Relaxed);
        self.execution_total_reads
            .fetch_add(total_reads, Ordering::Relaxed);
    }

    /// Block-wide sample from ordinary Wave-1 backing-store reads (excluding Tier-3 read-ahead),
    /// ensuring cold storage is still detected when Wave-1 warms ahead of Core 0 and units exceed
    /// `WARM_PROBE_MAX_GAS`.
    fn record_wave1_reads(&self, disk_reads: u64, total_reads: u64) {
        if disk_reads > 0 {
            self.saw_disk_read.store(true, Ordering::Relaxed);
        }
        if total_reads == 0 {
            return;
        }
        self.wave1_disk_reads
            .fetch_add(disk_reads.min(total_reads), Ordering::Relaxed);
        self.wave1_total_reads
            .fetch_add(total_reads, Ordering::Relaxed);
    }

    /// Summarizes one batch source over the whole block into `(steps, target_ppm, disk_steps)`
    /// bounded by `max_steps`. Inputs are fixed-point weights scaled by [`CLASSIFIER_WEIGHT_SCALE`].
    fn summarize_weights(
        disk_weight: u64,
        warm_weight: u64,
        max_steps: usize,
    ) -> (usize, u64, usize) {
        let total = (disk_weight as u128).saturating_add(warm_weight as u128);
        if total == 0 || max_steps == 0 {
            return (0, 0, 0);
        }
        let steps_u128 = total / (CLASSIFIER_WEIGHT_SCALE as u128);
        let steps = usize::try_from(steps_u128)
            .unwrap_or(max_steps)
            .max(1)
            .min(max_steps);
        let target_ppm = ((disk_weight as u128).saturating_mul(1_000_000) / total) as u64;
        // Count the source as cold-block evidence when >25% of its sampled weight hit disk
        // (matching `COLD_STORE_SHARE_PPM`).
        let disk_steps = if (disk_weight as u128).saturating_mul(4) > total {
            ((disk_weight as u128).saturating_mul(steps as u128) / total).max(1) as usize
        } else {
            0
        };
        (steps, target_ppm, disk_steps)
    }

    fn finish(&self) {
        let disc_cap = MAX_CLASSIFIER_STEPS_PER_BLOCK
            - MAX_STATIC_CLASSIFIER_STEPS_PER_BLOCK
            - MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK;
        let saw_disk = self.saw_disk_read.load(Ordering::Relaxed);

        let disc_disk = self.discovery_disk_weight.load(Ordering::Relaxed);
        let mut disc_warm = self.discovery_warm_weight.load(Ordering::Relaxed);
        if !saw_disk {
            let zero_miss_scaled = (self.zero_miss_warm_steps.load(Ordering::Relaxed) as u64)
                .saturating_mul(CLASSIFIER_WEIGHT_SCALE);
            disc_warm = disc_warm.saturating_add(zero_miss_scaled);
        }
        let (disc_steps, disc_ppm, disc_disk_steps) =
            Self::summarize_weights(disc_disk, disc_warm, disc_cap);

        let (static_steps, static_ppm, static_disk_steps) = Self::summarize_weights(
            self.static_disk_weight.load(Ordering::Relaxed),
            self.static_warm_weight.load(Ordering::Relaxed),
            MAX_STATIC_CLASSIFIER_STEPS_PER_BLOCK,
        );

        const MIN_EXECUTION_READS: u64 = 8;
        let summarize_reads = |disk: u64, total: u64, max_steps: usize| -> (usize, u64, usize) {
            let disk = disk.min(total);
            if total < MIN_EXECUTION_READS {
                return (0, 0, 0);
            }
            let steps = usize::try_from(total).unwrap_or(max_steps).min(max_steps);
            let target_ppm = ((disk as u128).saturating_mul(1_000_000) / (total as u128)) as u64;
            let disk_steps = if disk.saturating_mul(4) > total {
                ((disk as u128).saturating_mul(steps as u128) / (total as u128)).max(1) as usize
            } else {
                0
            };
            (steps, target_ppm, disk_steps)
        };

        let exec_disk = self.execution_disk_reads.load(Ordering::Relaxed);
        let exec_total = self.execution_total_reads.load(Ordering::Relaxed);
        let wave1_disk = self.wave1_disk_reads.load(Ordering::Relaxed);
        let wave1_total = self.wave1_total_reads.load(Ordering::Relaxed);

        let (exec_steps, exec_ppm, exec_disk_steps) = summarize_reads(
            exec_disk,
            exec_total,
            MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK,
        );
        let (wave1_steps, wave1_ppm, wave1_disk_steps) = summarize_reads(
            wave1_disk,
            wave1_total,
            MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK,
        );
        // Also evaluate combined Core-0 + Wave-1 point reads against the 8-read minimum so a
        // block splitting cold reads across both paths (e.g. 4 on Core 0 + 4 on Wave 1) still
        // updates the classifier.
        let (combined_steps, combined_ppm, combined_disk_steps) = summarize_reads(
            exec_disk.saturating_add(wave1_disk),
            exec_total.saturating_add(wave1_total),
            MAX_EXECUTION_CLASSIFIER_STEPS_PER_BLOCK,
        );
        let (combined_only_steps, combined_only_ppm, combined_only_disk_steps) =
            if exec_steps == 0 && wave1_steps == 0 {
                (combined_steps, combined_ppm, combined_disk_steps)
            } else {
                (0, 0, 0)
            };

        let total_steps =
            disc_steps + static_steps + exec_steps + wave1_steps + combined_only_steps;
        let disk_steps = disc_disk_steps
            + static_disk_steps
            + exec_disk_steps
            + wave1_disk_steps
            + combined_only_disk_steps
            + if combined_only_steps == 0 && exec_disk_steps == 0 && wave1_disk_steps == 0 {
                combined_disk_steps
            } else {
                0
            };
        let warm_steps = total_steps.saturating_sub(disk_steps);
        let primary = if total_steps > 0 {
            let weighted_ppm = (((disc_steps as u128) * (disc_ppm as u128)
                + (static_steps as u128) * (static_ppm as u128)
                + (exec_steps as u128) * (exec_ppm as u128)
                + (wave1_steps as u128) * (wave1_ppm as u128)
                + (combined_only_steps as u128) * (combined_only_ppm as u128))
                / (total_steps as u128)) as u64;
            (
                weighted_ppm,
                total_steps.min(MAX_CLASSIFIER_STEPS_PER_BLOCK),
            )
        } else {
            (0, 0)
        };
        // Core-0 and ordinary Wave-1 execution stalls are direct ground truth: evaluate each cold
        // execution source (and their combination) as monotone override candidates alongside the
        // full weighted block average so warm discovery batches never dilute or amplify cold
        // execution evidence and more disk reads never reduce the post-block EWMA.
        let mut overrides = [(0u64, 0usize); 3];
        let mut override_len = 0usize;
        if exec_disk_steps > 0 {
            overrides[override_len] = (exec_ppm, exec_steps.min(MAX_CLASSIFIER_STEPS_PER_BLOCK));
            override_len += 1;
        }
        if wave1_disk_steps > 0 {
            overrides[override_len] = (wave1_ppm, wave1_steps.min(MAX_CLASSIFIER_STEPS_PER_BLOCK));
            override_len += 1;
        }
        if exec_disk_steps > 0 && wave1_disk_steps > 0 {
            let both_steps = exec_steps + wave1_steps;
            let both_ppm = (((exec_steps as u128) * (exec_ppm as u128)
                + (wave1_steps as u128) * (wave1_ppm as u128))
                / (both_steps as u128)) as u64;
            overrides[override_len] = (both_ppm, both_steps.min(MAX_CLASSIFIER_STEPS_PER_BLOCK));
            override_len += 1;
        } else if combined_disk_steps > 0 {
            overrides[override_len] = (
                combined_ppm,
                combined_steps.min(MAX_CLASSIFIER_STEPS_PER_BLOCK),
            );
            override_len += 1;
        }
        self.classifier.commit_block_with_overrides(
            self.block_number,
            primary,
            &overrides[..override_len],
            disk_steps,
            warm_steps,
        );
    }
}

#[cfg(feature = "rayon")]
static COLD_STORE: ColdStoreClassifier = ColdStoreClassifier::new();

/// Whether warming reads have lately been going to the disk, which is when discovery passes
/// pay for rerunning transactions.
#[cfg(feature = "rayon")]
fn store_reads_are_cold() -> bool {
    COLD_STORE.is_cold()
}

/// Controls whether a [`fetch_misses`] call feeds the global cold-store classifier.
/// Tier-3 [`ReadAhead`] uses [`FetchSampling::LocalOnly`] so cold outlier transactions
/// cannot trip full-block cold discovery on subsequent blocks.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy)]
enum FetchSampling<'a> {
    Global(&'a BlockReadSampler<'a>),
    LocalOnly,
}

/// Reads every missed key through `store`, which keeps what it reads, using batched sorted
/// `multi_get` (`io_uring` `async_io` when enabled) for accounts, bytecodes, and storage slots.
/// Accounts+codes and storage slots target separate RocksDB CFs, so when both are non-empty
/// they run concurrently via `rayon::join` (work-stealing on the same pool guarantees no
/// Rayon <-> I/O wait cycle even when a freshly-initialized store falls back to parallel trie
/// walks). On a pool of one worker they run one after the other on the calling thread: the
/// store's own parallel reads need that worker, so it must not wait on another thread for them.
/// Errors are dropped: a key that fails here is read again by whoever needs it.
#[cfg(feature = "rayon")]
fn fetch_misses(
    store: &Arc<dyn Database>,
    misses: WarmMisses,
    sampling: FetchSampling<'_>,
    in_dedicated_pool: bool,
) {
    let accounts: Vec<Address> = misses.accounts.into_iter().collect();
    let slots: Vec<(Address, H256)> = misses.slots.into_iter().collect();
    let codes: Vec<H256> = misses.codes.into_iter().collect();
    let code_lengths: Vec<H256> = misses.code_lengths.into_iter().collect();

    let has_acct_or_code = !accounts.is_empty() || !codes.is_empty() || !code_lengths.is_empty();
    let has_slots = !slots.is_empty();
    if !has_acct_or_code && !has_slots {
        return;
    }

    let measure_io = matches!(sampling, FetchSampling::Global(_));
    let sample_counts = |counts: ethrex_common::utils::backend_read_metrics::BatchReadCounts| {
        if let FetchSampling::Global(sampler) = sampling {
            sampler.record_batch_counts(counts);
        }
    };

    let fetch_slots = |store: &Arc<dyn Database>, slots: Vec<(Address, H256)>| {
        for chunk in slots.chunks(FETCH_CHUNK_KEYS) {
            match store.prefetch_storage_batched(chunk, measure_io) {
                Ok(counts) => sample_counts(counts),
                Err(_) => break,
            }
        }
    };

    let fetch_accounts_and_codes = |store: &Arc<dyn Database>,
                                    accounts: Vec<Address>,
                                    mut codes: Vec<H256>,
                                    code_lengths: Vec<H256>| {
        for chunk in accounts.chunks(FETCH_CHUNK_KEYS) {
            match store.prefetch_accounts_batched(chunk, measure_io) {
                Ok((acct_codes, counts)) => {
                    codes.extend(acct_codes);
                    sample_counts(counts);
                }
                Err(_) => return,
            }
        }
        for chunk in codes.chunks(FETCH_CHUNK_KEYS) {
            // Backend bytecode reads are timed strictly before jumpdest decoding so cold code
            // I/O sets `saw_disk_read` and feeds the classifier without charging CPU decode time.
            match store.prefetch_codes_batched(chunk, measure_io) {
                Ok((_, counts)) => sample_counts(counts),
                Err(_) => return,
            }
        }
        for hash in code_lengths {
            if store.cached_code_metadata(hash).is_some() {
                continue;
            }
            // Scope the lookup so metadata LRU hits record 0 reads and legacy fallbacks to
            // `get_account_code` time only the backend lookup (excluding jumpdest decode).
            let scope = measure_io.then(ethrex_common::utils::backend_read_metrics::Scope::enter);
            if store.get_code_metadata(hash).is_err() {
                return;
            }
            if let Some(scope) = scope {
                let (disk, total) = scope.take();
                sample_counts(
                    ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_point_reads(
                        disk, total,
                    ),
                );
            }
        }
    };

    if has_acct_or_code && has_slots {
        if rayon::current_num_threads() <= 1 {
            // A spawned thread belongs to no pool, so the store's parallel bytecode reads would
            // queue on the global pool; with one worker, that worker can be this thread, blocked
            // joining the spawned one.
            fetch_accounts_and_codes(store, accounts, codes, code_lengths);
            fetch_slots(store, slots);
        } else if in_dedicated_pool {
            // Inside `read_ahead_pool` / `wave2_rewarm_pool`, sibling threads are dedicated to
            // parked loops and cannot steal `rayon::join` work; use a scoped OS thread so
            // accounts+codes and storage slots still fetch concurrently while containing panics.
            std::thread::scope(|s| {
                s.spawn(|| {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            fetch_accounts_and_codes(store, accounts, codes, code_lengths)
                        }))
                    {
                        dispose_panic_payload(payload);
                    }
                });
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_slots(store, slots)
                })) {
                    dispose_panic_payload(payload);
                }
            });
        } else {
            rayon::join(
                || {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            fetch_accounts_and_codes(store, accounts, codes, code_lengths)
                        }))
                    {
                        dispose_panic_payload(payload);
                    }
                },
                || {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            fetch_slots(store, slots)
                        }))
                    {
                        dispose_panic_payload(payload);
                    }
                },
            );
        }
    } else if has_acct_or_code {
        fetch_accounts_and_codes(store, accounts, codes, code_lengths);
    } else {
        fetch_slots(store, slots);
    }
}

impl LEVM {
    /// Execute a block and return the execution result.
    ///
    /// Also records and returns the Block Access List (EIP-7928) for Amsterdam+ forks.
    /// The BAL will be `None` for pre-Amsterdam forks.
    pub fn execute_block(
        block: &Block,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        stateless_validator: Option<&dyn StatelessValidator>,
    ) -> Result<(BlockExecutionResult, Option<BlockAccessList>), EvmError> {
        let chain_config = db.store.get_chain_config()?;
        let is_amsterdam = chain_config.is_amsterdam_activated(block.header.timestamp);
        // EIP-8079 (LStar+): compute burned fees
        let is_lstar = chain_config.is_lstar_activated(block.header.timestamp);

        // EIP-7928 BlockAccessIndex is uint32. Block validity forbids >= 2^32 txs
        // long before we'd reach this point, but guard the invariant explicitly
        // so any upstream bug that inflates tx counts panics in debug instead of
        // silently producing a `u32::MAX` index.
        debug_assert!(
            block.body.transactions.len() < u32::MAX as usize,
            "tx count overflows u32 BlockAccessIndex"
        );

        // Enable BAL recording for Amsterdam+ forks
        if is_amsterdam {
            db.enable_bal_recording();
            // Set index 0 for pre-execution phase (system contracts)
            db.set_bal_index(0);
        }

        Self::prepare_block(block, db, vm_type, crypto)?;

        // Block-invariant EVM config + chain id + base blob fee, computed once and
        // reused by every tx (mirrors `execute_block_pipeline`): avoids a per-tx
        // chain-config copy, fork/blob-schedule recompute, and `fake_exponential` call.
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, &block.header);
        let chain_id = chain_config.chain_id;
        let base_blob_fee_per_gas =
            get_base_fee_per_blob_gas(block.header.excess_blob_gas, &evm_config)?;
        // Stack, memory, initcode, and substate buffer pools reused across txs (each tx draws from
        // them and reclaims into them).
        let mut shared_stack_pool = Vec::with_capacity(STACK_LIMIT);
        let mut shared_memory_pool = Vec::with_capacity(1);
        let mut shared_initcode_pool = Vec::new();
        let mut shared_substate_pool: Option<Substate> = None;

        let n_txs = block.body.transactions.len();
        let mut receipts = Vec::with_capacity(n_txs);
        let mut tx_gas_breakdowns: Vec<TxGasBreakdown> = Vec::with_capacity(n_txs);
        // Cumulative gas for receipts (POST-REFUND per EIP-7778)
        let mut cumulative_gas_used = 0_u64;
        // Block gas accounting (PRE-REFUND for Amsterdam+ per EIP-7778)
        let mut block_gas_used = 0_u64;
        // EIP-8037 (Amsterdam+): track regular and state gas separately for block-level max()
        let mut block_regular_gas_used = 0_u64;
        let mut block_state_gas_used = 0_u64;
        let transactions_with_sender =
            block
                .body
                .get_transactions_with_sender(crypto)
                .map_err(|error| {
                    EvmError::Transaction(format!("Couldn't recover addresses with error: {error}"))
                })?;

        for (tx_idx, (tx, tx_sender)) in transactions_with_sender.into_iter().enumerate() {
            // Pre-tx gas limit guard:
            // Pre-Amsterdam: reject tx if cumulative post-refund gas + tx.gas > block limit.
            // Amsterdam+: skip — EIP-8037's 2D gas model means cumulative gas (regular +
            // state) can legally exceed the block gas limit as long as
            // max(sum_regular, sum_state) stays within it. Block-level overflow is
            // detected post-execution.
            if !is_amsterdam {
                check_gas_limit(cumulative_gas_used, tx.gas_limit(), block.header.gas_limit)?;
            }

            // EIP-8037 (Amsterdam+, PR #2703): per-tx 2D inclusion check.
            if is_amsterdam {
                check_2d_gas_allowance(
                    tx,
                    block_regular_gas_used,
                    block_state_gas_used,
                    block.header.gas_limit,
                )?;
            }

            // Set BAL index for this transaction (1-indexed per EIP-7928)
            if is_amsterdam {
                let bal_index = u32::try_from(tx_idx + 1).unwrap_or(u32::MAX);
                db.set_bal_index(bal_index);

                // Record tx sender for BAL. The recipient is recorded when the prepare
                // region loads it (default_hook), per the EIP-7928 v7.1.0 update: an
                // EIP-7702 auth halt before the recipient load must exclude it.
                if let Some(recorder) = db.bal_recorder_mut() {
                    recorder.record_touched_address(tx_sender);
                }
            }

            let report = Self::execute_tx_in_block(
                tx,
                tx_sender,
                &block.header,
                db,
                vm_type,
                base_blob_fee_per_gas,
                &mut shared_stack_pool,
                &mut shared_memory_pool,
                &mut shared_initcode_pool,
                &mut shared_substate_pool,
                false,
                false,
                crypto,
                evm_config,
                chain_id,
                stateless_validator,
            )?;

            tx_gas_breakdowns.push(TxGasBreakdown::from_report(
                tx_idx,
                tx.hash(crypto),
                &report,
            ));

            // EIP-7778: gas_spent (POST-REFUND) for receipt cumulative_gas_used
            cumulative_gas_used += report.gas_spent;

            // EIP-8037 (Amsterdam+): block_gas_used = max(sum_regular, sum_state)
            // For pre-Amsterdam, state_gas_used is always 0 so gas_used == regular_gas.
            let tx_state_gas = report.state_gas_used;
            let tx_regular_gas = report.gas_used.saturating_sub(tx_state_gas);
            block_regular_gas_used = block_regular_gas_used.saturating_add(tx_regular_gas);
            block_state_gas_used = block_state_gas_used.saturating_add(tx_state_gas);

            if is_amsterdam {
                // Amsterdam+: block gas = max(regular_sum, state_sum)
                block_gas_used = block_regular_gas_used.max(block_state_gas_used);
                ::tracing::debug!(
                    "EIP-8037 validate tx[{tx_idx}]: regular={tx_regular_gas} state={tx_state_gas} gas_used={} gas_spent={} block_regular={block_regular_gas_used} block_state={block_state_gas_used} block_max={block_gas_used}",
                    report.gas_used,
                    report.gas_spent,
                );

                // DoS protection: early exit if either regular or state gas exceeds the limit.
                // Since block_gas_used = max(regular, state), if either component exceeds
                // the limit, we know the block is invalid and can safely reject without
                // violating EIP-8037 semantics.
                if block_regular_gas_used > block.header.gas_limit
                    || block_state_gas_used > block.header.gas_limit
                {
                    return Err(EvmError::Transaction(format!(
                        "Gas allowance exceeded: Block gas used overflow: \
                         block_gas_used {block_gas_used} > block_gas_limit {}",
                        block.header.gas_limit
                    )));
                }
            } else {
                block_gas_used = block_gas_used.saturating_add(report.gas_used);
            }

            let mut receipt = Receipt::new(
                tx.tx_type(),
                matches!(report.result, TxResult::Success),
                cumulative_gas_used,
                report.logs,
            );

            // For frame transactions, propagate payer and per-frame receipts
            if matches!(tx, Transaction::FrameTransaction(_)) {
                receipt.payer = report.payer_address;
                receipt.frame_receipts = frame_receipts_from(report.frame_results);
            }

            receipts.push(receipt);
        }

        // EIP-7778 (Amsterdam+): block-level gas overflow check.
        // Per-tx checks are skipped for Amsterdam because block gas is computed
        // from pre-refund values; overflow can only be detected after execution.
        if is_amsterdam && block_gas_used > block.header.gas_limit {
            return Err(EvmError::Transaction(format!(
                "Gas allowance exceeded: Block gas used overflow: \
                 block_gas_used {block_gas_used} > block_gas_limit {}",
                block.header.gas_limit
            )));
        }

        // Set BAL index for post-execution phase (withdrawals + requests)
        //
        // Withdrawals are applied BEFORE the request system calls. EIP-7002 places its
        // system call "at the end of processing any execution block ... after processing
        // all transactions and after performing the block body withdrawal requests
        // validations", and EELS `apply_body` calls `process_withdrawals` then
        // `process_general_purpose_requests`. The order is observable only when a
        // withdrawal credits an address whose own system call then spends that balance in
        // the same block, which no real predeploy does; the EEST case
        // `bal_withdrawals_and_dequeues_net_balance_at_last_index` constructs exactly that.
        // geth runs its request system calls first (`PostExecution` precedes `Finalize`),
        // so this follows the spec rather than geth.
        if is_amsterdam {
            let post_tx_index =
                u32::try_from(block.body.transactions.len() + 1).unwrap_or(u32::MAX);
            db.set_bal_index(post_tx_index);

            // Record ALL withdrawal recipients for BAL per EIP-7928:
            // "Withdrawal recipients regardless of amount"
            // The amount filter only applies to balance_changes, not touched_addresses
            if let Some(withdrawals) = &block.body.withdrawals
                && let Some(recorder) = db.bal_recorder_mut()
            {
                recorder.extend_touched_addresses(withdrawals.iter().map(|w| w.address));
            }
        }

        if let Some(withdrawals) = &block.body.withdrawals {
            Self::process_withdrawals(db, withdrawals)?;
        }

        // TODO: I don't like deciding the behavior based on the VMType here.
        // TODO2: Revise this, apparently extract_all_requests_levm is not called
        // in L2 execution, but its implementation behaves differently based on this.
        let requests = match vm_type {
            VMType::L1 => extract_all_requests_levm(&receipts, db, &block.header, vm_type, crypto)?,
            VMType::L2(_) => Default::default(),
        };

        // Extract BAL if recording was enabled
        let bal = db.take_bal();

        Ok((
            BlockExecutionResult {
                receipts,
                requests,
                block_gas_used,
                // cumulative_gas_used is accumulated as += report.gas_spent (post-refund).
                burned_fees: is_lstar
                    .then(|| lstar_burned_fees(&chain_config, &block.header, cumulative_gas_used)),
                tx_gas_breakdowns,
                precomputed_receipts_root_and_bloom: None,
            },
            bal,
        ))
    }

    /// `merkleizer` is `Some` on the streaming (non-BAL) path; the BAL validation path
    /// passes `None` because the caller merkleizes optimistically from the input BAL and
    /// the EVM-side `bal_to_account_updates` send is then redundant work.
    ///
    /// Emits one debug event per block on [`BAL_EXECUTION_TARGET`] naming the executor
    /// chosen and, for the sequential one, why.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_block_pipeline(
        block: &Block,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        merkleizer: Option<Sender<Vec<AccountUpdate>>>,
        queue_length: &AtomicUsize,
        crypto: &dyn Crypto,
        header_bal: Option<Arc<BlockAccessList>>,
        bal_parallel_exec_enabled: bool,
        stateless_validator: Option<&dyn StatelessValidator>,
        warmed: Option<&WarmedTxs>,
    ) -> Result<(BlockExecutionResult, Option<BlockAccessList>), EvmError> {
        Self::execute_block_pipeline_with_tx_cache(
            block,
            db,
            vm_type,
            merkleizer,
            queue_length,
            crypto,
            header_bal,
            bal_parallel_exec_enabled,
            stateless_validator,
            warmed,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_block_pipeline_with_tx_cache(
        block: &Block,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        merkleizer: Option<Sender<Vec<AccountUpdate>>>,
        queue_length: &AtomicUsize,
        crypto: &dyn Crypto,
        header_bal: Option<Arc<BlockAccessList>>,
        bal_parallel_exec_enabled: bool,
        stateless_validator: Option<&dyn StatelessValidator>,
        warmed: Option<&WarmedTxs>,
        tx_cache: Option<&BlockTxCache>,
    ) -> Result<(BlockExecutionResult, Option<BlockAccessList>), EvmError> {
        let block_warmed =
            warmed.filter(|w| w.matches_block(&block.header, &block.body.transactions));
        let tx_cache = tx_cache
            .filter(|c| c.matches_bound_slice(&block.body.transactions))
            .or_else(|| block_warmed.and_then(WarmedTxs::tx_cache))
            .or(tx_cache);
        // Only L1 + native-crypto warmers consume overlay updates or produce reusable captures;
        // disable replay and overlay publication for L2 or custom crypto providers.
        let warmed =
            block_warmed.filter(|_| matches!(vm_type, VMType::L1) && crypto.is_native_crypto());
        // Compute the block header digest once directly from current fields when replay slots are
        // attached, bypassing any caller-copied stale `header.hash` OnceCell.
        let verified_header_hash = warmed
            .is_some()
            .then(|| block.header.compute_block_hash(&NativeCrypto));
        let chain_config = db.store.get_chain_config()?;
        let is_amsterdam = chain_config.is_amsterdam_activated(block.header.timestamp);
        let is_lstar = chain_config.is_lstar_activated(block.header.timestamp);
        // Block-invariant EVM config + chain id, computed once and reused by every tx
        // (avoids a per-tx chain-config dyn-dispatch copy + fork/blob-schedule recompute).
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, &block.header);
        let chain_id = chain_config.chain_id;

        // EIP-7928 BlockAccessIndex invariant — see `execute_block` for rationale.
        debug_assert!(
            block.body.transactions.len() < u32::MAX as usize,
            "tx count overflows u32 BlockAccessIndex"
        );

        let sequential_reason = sequential_execution_reason(
            header_bal.is_some(),
            is_amsterdam,
            bal_parallel_exec_enabled,
        );
        ::tracing::debug!(
            target: BAL_EXECUTION_TARGET,
            block = block.header.number,
            hash = %format_args!("{:#x}", block.hash()),
            path = if sequential_reason.is_some() { "sequential" } else { "parallel" },
            reason = sequential_reason.unwrap_or_default(),
            "Executing block"
        );
        #[cfg(not(feature = "rayon"))]
        // Without rayon there is no parallel BAL path, so these are unused.
        // Adding dummy let to avoid unused warnings.
        let _ = (header_bal, bal_parallel_exec_enabled);
        #[cfg(feature = "rayon")]
        // When BAL is provided (Amsterdam+ validation path): use parallel execution.
        // The `is_amsterdam` gate is required: `execute_block_parallel` (and the
        // optimistic merkleization it feeds) is only correct on Amsterdam+; a
        // pre-Amsterdam call here in release would skip the inner debug_assert.
        // `--no-bal-parallel-exec` opts out and falls through to the sequential pipeline below.
        // See `sequential_execution_reason` for the full gate.
        if let Some(bal) = header_bal
            && sequential_reason.is_none()
        {
            // Validate header BAL structural properties before execution.
            // This catches index-out-of-bounds early, before wasting execution time.
            // Note: the EIP-7928 item-count cap is deferred until after transaction
            // processing so that transaction-level errors (e.g. gas allowance exceeded)
            // take priority, matching the reference implementation's validation order.
            // Seeding looks changes up by binary search, so the list must be in
            // canonical order before any transaction is seeded from it. Every caller is
            // meant to have checked this; the parallel path relies on it, so it checks
            // too.
            bal.validate_ordering()
                .map_err(|e| EvmError::Custom(format!("BAL validation failed: {e}")))?;
            validate_header_bal_indices(&bal, block.body.transactions.len())
                .map_err(|e| EvmError::Custom(e.to_string()))?;
            let transactions_with_sender = if let Some(cache) = tx_cache {
                cache.recover_all_senders(&block.body.transactions, crypto)?
            } else {
                block
                    .body
                    .get_transactions_with_sender(crypto)
                    .map_err(|error| {
                        EvmError::Transaction(format!(
                            "Couldn't recover addresses with error: {error}"
                        ))
                    })?
            };
            // Each transaction that loads an account builds its code from the BAL, so an
            // oversized code change must be rejected before any of them run.
            validate_bal_code_sizes(&bal, AMSTERDAM_MAX_CODE_SIZE)
                .map_err(|e| EvmError::Custom(format!("BAL validation failed: {e}")))?;

            // Shadow-record the system phases: their account cache also holds internal
            // loads the recorder never sees, so it can't say what they touched.
            db.enable_bal_recording();
            db.set_bal_index(PRE_BLOCK_BAL_INDEX);
            let prepare_result = Self::prepare_block(block, db, vm_type, crypto);
            let pre_block_bal = db.take_bal().unwrap_or_default();
            prepare_result?;

            // Build validation index once — shared across parallel execution and post-exec seeding.
            let validation_index = Arc::new(bal.build_validation_index());

            // Validate supplied-BAL entries at the pre-execution index (0). The
            // per-tx (`validate_tx_execution`) and withdrawal
            // (`validate_bal_withdrawal_index`) validators never reach index 0,
            // so a spurious no-op entry there would otherwise pass the parallel
            // path (it leaves the state root unchanged). Must run before
            // `get_state_transitions_tx` drains `current_accounts_state`.
            Self::validate_bal_pre_exec_index(db, &bal, &validation_index)?;

            // Drain system call state and snapshot for per-tx db seeding
            LEVM::get_state_transitions_tx(db)?;
            db.current_accounts_state.clear();
            let system_seed = Arc::new(std::mem::take(&mut db.initial_accounts_state));

            let parallel_result = Self::execute_block_parallel(
                block,
                &transactions_with_sender,
                db,
                vm_type,
                Arc::clone(&bal),
                merkleizer.as_ref(),
                queue_length,
                system_seed,
                &pre_block_bal,
                crypto,
                Arc::clone(&validation_index),
                stateless_validator,
                tx_cache,
            );

            // If parallel execution failed (e.g. BAL validation), still check system
            // contracts — SystemContractCallFailed takes priority over BAL errors.
            // The BAL may be inconsistent for blocks that are fundamentally invalid
            // due to a failing system contract.
            let (
                receipts,
                block_gas_used,
                mut unread_storage_reads,
                mut unaccessed_pure_accounts,
                tx_gas_breakdowns,
            ) = match parallel_result {
                Ok(result) => result,
                Err(parallel_err) => {
                    let last_tx_idx =
                        u32::try_from(block.body.transactions.len()).unwrap_or(u32::MAX);
                    if Self::seed_db_from_bal(
                        db,
                        &bal,
                        last_tx_idx,
                        &validation_index.accounts_by_min_index,
                    )
                    .is_ok()
                        && let VMType::L1 = vm_type
                        && let Err(e @ EvmError::SystemContractCallFailed(_)) =
                            extract_all_requests_levm(&[], db, &block.header, vm_type, crypto)
                    {
                        return Err(e);
                    }
                    return Err(parallel_err);
                }
            };

            // Seed main db with post-tx state (excluding withdrawal effects) so
            // request extraction system calls see user-queued requests on predeploys.
            // Withdrawal index is n_txs+1 in BAL; we use n_txs to avoid double-applying
            // withdrawal balances (process_withdrawals handles those below).
            let last_tx_idx = u32::try_from(block.body.transactions.len()).unwrap_or(u32::MAX);
            // Eager seed retained: lazy_bal cursor is per-tx only; outer DB has no cursor.
            Self::seed_db_from_bal(
                db,
                &bal,
                last_tx_idx,
                &validation_index.accounts_by_min_index,
            )?;

            let withdrawal_bal_idx = u32::try_from(block.body.transactions.len())
                .map(|n| n.saturating_add(1))
                .unwrap_or(u32::MAX);
            db.enable_bal_recording();
            db.set_bal_index(withdrawal_bal_idx);

            // Withdrawals precede the request system calls; see the ordering note on
            // the sequential path above. The db was seeded at `last_tx_idx` (post-tx,
            // pre-withdrawal), so applying withdrawals here and then extracting
            // requests lets the system calls observe the withdrawal credits.
            let post_block_result = (|| -> Result<Vec<Requests>, EvmError> {
                if let Some(withdrawals) = &block.body.withdrawals {
                    Self::process_withdrawals(db, withdrawals)?;
                }

                let requests = match vm_type {
                    VMType::L1 => {
                        extract_all_requests_levm(&receipts, db, &block.header, vm_type, crypto)?
                    }
                    VMType::L2(_) => Default::default(),
                };
                Ok(requests)
            })();
            let post_block_bal = db.take_bal().unwrap_or_default();
            let requests = post_block_result?;
            // State transitions for merkleizer come from bal_to_account_updates,
            // not from db — no need to call send_state_transitions_tx here.

            // Validate BAL entries at the withdrawal index against actual
            // post-withdrawal/request state. `saturating_add(1)` prevents a
            // release-build wrap if `n == u32::MAX` (debug_assert on tx count
            // catches this upstream, but belt-and-braces).
            let withdrawal_idx = u32::try_from(block.body.transactions.len())
                .map(|n| n.saturating_add(1))
                .unwrap_or(u32::MAX);
            Self::validate_bal_withdrawal_index(db, &bal, withdrawal_idx, &validation_index)?;

            // Mark storage_reads that occurred during the withdrawal/request phase.
            if !unread_storage_reads.is_empty() {
                for (addr, acct) in &db.current_accounts_state {
                    for key in acct.storage.keys() {
                        unread_storage_reads.remove(&(*addr, *key));
                    }
                }
            }

            // Mark pure-access accounts touched during the withdrawal/request phase.
            // All withdrawal recipients (including 0-amount) are marked because the
            // BAL recorder calls extend_touched_addresses for them, even though
            // process_withdrawals only records a balance change for amount > 0.
            if !unaccessed_pure_accounts.is_empty() {
                if let Some(withdrawals) = &block.body.withdrawals {
                    for w in withdrawals {
                        unaccessed_pure_accounts.remove(&w.address);
                    }
                }
                for canon in post_block_bal.accounts() {
                    // EIP-7928: only user-tx touches legitimize a bare SYSTEM_ADDRESS entry.
                    if canon.address == SYSTEM_ADDRESS {
                        continue;
                    }
                    unaccessed_pure_accounts.remove(&canon.address);
                }
            }

            Self::validate_bal_covers(
                &db.current_accounts_state,
                &post_block_bal,
                &bal,
                &validation_index,
                "the withdrawal/request phase",
                withdrawal_bal_idx,
            )?;

            // EIP-7928 records withdrawal recipients regardless of amount, but
            // `process_withdrawals` only records a balance change for amount > 0.
            if let Some(withdrawals) = &block.body.withdrawals {
                for w in withdrawals {
                    if !validation_index.addr_to_idx.contains_key(&w.address) {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed: withdrawal recipient {:?} is missing \
                             from BAL",
                            w.address
                        )));
                    }
                }
            }

            // Any remaining unread storage_reads are extraneous BAL entries. The set is
            // seeded and walks in a different order on every run, so name the lowest
            // leftover: every node then reports the same entry for the same block.
            if let Some((addr, key)) = unread_storage_reads.iter().min() {
                let slot = ethrex_common::BigEndianHash::into_uint(key);
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: storage_read for account {addr:?} slot \
                     {slot} was never actually read during block execution"
                )));
            }

            // Any remaining pure-access accounts were never accessed during execution.
            // Lowest first, as above.
            if let Some(addr) = unaccessed_pure_accounts.iter().min() {
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: account {addr:?} has no mutations \
                     and no storage reads but was never accessed during block execution"
                )));
            }

            // Only the Engine API checked ordering. Two changes at one index pass the
            // `find_exact_change_*` lookups (first entry) while synthesis uses the last.
            bal.validate_ordering()
                .map_err(|e| EvmError::Custom(format!("BAL validation failed: {e}")))?;

            // EIP-7928 size cap: validated after execution so that transaction-level
            // errors (e.g. gas allowance exceeded) take priority.
            validate_block_access_list_size(&block.header, &chain_config, &bal)
                .map_err(|e| EvmError::Custom(e.to_string()))?;

            // EIP-8079: burn basis is post-refund Σ gas_spent.
            // Each receipt's cumulative_gas_used += report.gas_spent (post-refund);
            // the last receipt holds the block total. Compute before `receipts` is moved.
            let post_refund_gas = receipts.last().map(|r| r.cumulative_gas_used).unwrap_or(0);
            let burned_fees_par =
                is_lstar.then(|| lstar_burned_fees(&chain_config, &block.header, post_refund_gas));

            return Ok((
                BlockExecutionResult {
                    receipts,
                    requests,
                    block_gas_used,
                    burned_fees: burned_fees_par,
                    tx_gas_breakdowns,
                    precomputed_receipts_root_and_bloom: None,
                },
                None,
            ));
        }

        // Sequential path (existing code, for block production and non-Amsterdam).
        // The non-BAL caller always provides a Sender; the BAL path returned above.
        // Surface a missing Sender as a normal error instead of panicking, so a
        // future refactor that reshapes the BAL branch can't silently break the
        // contract and bring down the executor thread.
        let Some(merkleizer) = merkleizer else {
            return Err(EvmError::Custom(
                "sequential execution path called without a merkleizer Sender".to_string(),
            ));
        };
        // Keep read-only storage slots warm across L1 streaming flushes using write-only dirty
        // tracking; L2 fee-token calls clone `vm.db`, so leave L2 on the draining flush path.
        if matches!(vm_type, VMType::L1) {
            db.enable_streaming_dirty_storage();
        }
        if is_amsterdam {
            db.enable_bal_recording();
            // Set index 0 for pre-execution phase (system contracts)
            db.set_bal_index(0);
        }

        #[cfg(feature = "rayon")]
        let _overlay_finish = warmed.map(OverlayFinishGuard);
        // Counts this thread's store reads for the cold-store classifier whenever the speculative
        // warmer is active (including `prepare_block` system calls), and also triggers Tier-3
        // read-ahead once transactions are armed in the loop below.
        #[cfg(feature = "rayon")]
        let _read_ahead_watch = warmed.map(|w| {
            let trigger_read_ahead = !is_amsterdam && !is_lstar && matches!(vm_type, VMType::L1);
            ReadAheadWatch::start(w, trigger_read_ahead)
        });
        Self::prepare_block(block, db, vm_type, crypto)?;
        // Publish system-contract writes (EIP-4788 / EIP-2935) into the committed overlay
        // so Wave-2 workers re-warming transactions that read those slots see the updated values.
        #[cfg(feature = "rayon")]
        if let Some(warmed) = warmed
            && (!db.current_accounts_state.is_empty() || !db.codes.is_empty())
        {
            let mut prep_accounts = Vec::with_capacity(db.current_accounts_state.len());
            let mut prep_slots = Vec::new();
            for (&addr, acc) in &db.current_accounts_state {
                prep_accounts.push((addr, OverlayAccount::of(acc)));
                for (&slot_key, &val) in &acc.storage {
                    prep_slots.push(((addr, slot_key), val));
                }
            }
            let prep_codes: Vec<Code> = db.codes.values().cloned().collect();
            warmed
                .overlay
                .publish(&prep_accounts, &prep_slots, &prep_codes);
        }

        // Compute base blob fee once for the entire block (block-invariant).
        let base_blob_fee_per_gas =
            get_base_fee_per_blob_gas(block.header.excess_blob_gas, &evm_config)?;

        let mut shared_stack_pool = Vec::with_capacity(STACK_LIMIT);
        // Holds at most one root memory buffer at a time (each tx pops one and reclaims one).
        let mut shared_memory_pool = Vec::with_capacity(1);
        // CREATE initcode buffers, reused across txs like the stacks.
        let mut shared_initcode_pool = Vec::new();
        // Reusable per-tx Substate hash tables / journal buffers.
        let mut shared_substate_pool: Option<Substate> = None;

        let n_txs = block.body.transactions.len();
        let mut receipts = Vec::with_capacity(n_txs);
        let mut tx_gas_breakdowns: Vec<TxGasBreakdown> = Vec::with_capacity(n_txs);
        // Cumulative gas for receipts (POST-REFUND per EIP-7778)
        let mut cumulative_gas_used = 0_u64;
        // Block gas accounting (PRE-REFUND for Amsterdam+ per EIP-7778)
        let mut block_gas_used = 0_u64;
        // EIP-8037 (Amsterdam+): track regular and state gas separately for block-level max()
        let mut block_regular_gas_used = 0_u64;
        let mut block_state_gas_used = 0_u64;
        // Starts at 2 to account for the two precompile calls done in `Self::prepare_block`.
        // The value itself can be safely changed.
        let mut tx_since_last_flush = 2;
        let mut reused_txs = 0_usize;
        #[cfg(feature = "rayon")]
        let same_parent_store = warmed.is_some_and(|w| w.matches_parent_store(&db.store));
        #[cfg(not(feature = "rayon"))]
        let same_parent_store = false;
        #[cfg(feature = "rayon")]
        let mut touched_buf = TxTouched {
            accounts: Vec::with_capacity(16),
            slots: Vec::with_capacity(32),
        };
        #[cfg(feature = "rayon")]
        let mut overlay_accts_buf: Vec<(Address, OverlayAccount)> = Vec::with_capacity(64);
        #[cfg(feature = "rayon")]
        let mut overlay_acct_only_count = 0_usize;
        #[cfg(feature = "rayon")]
        let mut overlay_deferred_count = 0_usize;
        #[cfg(feature = "rayon")]
        let mut overlay_slots_buf: Vec<((Address, H256), U256)> = Vec::with_capacity(32);
        #[cfg(feature = "rayon")]
        let mut overlay_codes_buf: Vec<Code> = Vec::new();
        #[cfg(feature = "rayon")]
        let mut published_overlay_codes: SeededHashSet<H256> = SeededHashSet::default();
        #[cfg(feature = "rayon")]
        let mut receipts_hasher = if n_txs >= 16 {
            StreamingReceiptsHasher::try_start(n_txs)
        } else {
            None
        };

        for (tx_idx, tx) in block.body.transactions.iter().enumerate() {
            // Senders are recovered as execution reaches them rather than all up front. Both the
            // block warmer and Core-0 execution coordinate through the shared `BlockTxCache` slot
            // (`OnceLock`), so over-cap transactions neither re-encode nor duplicate ECDSA recovery
            // and `GLOBAL_SIGNER_CACHE` is always populated on a miss.
            let tx_sender = match tx_cache {
                Some(cache) => cache.tx_sender_at(&block.body.transactions, tx_idx, crypto),
                None => tx.sender(crypto),
            }
            .map_err(|error| {
                EvmError::Transaction(format!("Couldn't recover addresses with error: {error}"))
            })?;
            // Pre-tx gas limit guard:
            // Pre-Amsterdam: reject tx if cumulative post-refund gas + tx.gas > block limit.
            // Amsterdam+: skip — EIP-8037's 2D gas model means cumulative gas (regular +
            // state) can legally exceed the block gas limit as long as
            // max(sum_regular, sum_state) stays within it. Block-level overflow is
            // detected post-execution.
            if !is_amsterdam {
                check_gas_limit(cumulative_gas_used, tx.gas_limit(), block.header.gas_limit)?;
            }

            // EIP-8037 (Amsterdam+, PR #2703): per-tx 2D inclusion check.
            if is_amsterdam {
                check_2d_gas_allowance(
                    tx,
                    block_regular_gas_used,
                    block_state_gas_used,
                    block.header.gas_limit,
                )?;
            }

            // Set BAL index for this transaction (1-indexed per EIP-7928)
            if is_amsterdam {
                let bal_index = u32::try_from(tx_idx + 1).unwrap_or(u32::MAX);
                db.set_bal_index(bal_index);

                // Record tx sender for BAL. The recipient is recorded when the prepare
                // region loads it (default_hook), per the EIP-7928 v7.1.0 update: an
                // EIP-7702 auth halt before the recipient load must exclude it.
                if let Some(recorder) = db.bal_recorder_mut() {
                    recorder.record_touched_address(tx_sender);
                }
            }

            // A transaction the warmer ran on the same state it reads here gives the same result,
            // so take that result instead of running it again. The warmer runs without the
            // stateless validator, which only the LStar EXECUTE precompile uses.
            let reusable = warmed.filter(|_| {
                !is_amsterdam
                    && !is_lstar
                    && matches!(vm_type, VMType::L1)
                    && crypto.is_native_crypto()
                    && !matches!(tx, Transaction::FrameTransaction(_))
            });
            let mut tx_hash_cached: Option<H256> = None;
            let mut resolve_tx_hash = || {
                *tx_hash_cached.get_or_insert_with(|| {
                    tx_cache.map_or_else(
                        || tx.verified_canonical_hash(crypto),
                        |cache| cache.tx_hash_at(&block.body.transactions, tx_idx, crypto),
                    )
                })
            };
            let warmed_tx = reusable.and_then(|warmed| warmed.take_or_wait(tx_idx, tx.gas_limit()));
            let (report, precomputed_bloom) = match warmed_tx {
                Some(warmed_tx)
                    // Verify capture-time provenance (verified tx hash, recovered sender, chain
                    // ID, EVM config, and block header) before read validation, and treat backend
                    // read errors during speculative validation as a cache miss so randomized
                    // read-check order can never turn a stale capture into an import error.
                    if let Some(verified_header_hash) = verified_header_hash
                        && warmed_tx.matches_provenance(
                            resolve_tx_hash(),
                            tx_sender,
                            block.header.parent_hash,
                            chain_id,
                            &evm_config,
                            verified_header_hash,
                        )
                        && warmed_tx
                            .holds(
                                db,
                                tx,
                                &block.header,
                                base_blob_fee_per_gas,
                                same_parent_store,
                            )
                            .unwrap_or(false) =>
                {
                    reused_txs += 1;
                    #[cfg(feature = "rayon")]
                    let overlay_arg =
                        warmed
                            .filter(|_| tx_idx + 1 < n_txs)
                            .map(|w| OverlayPublishBuf {
                                overlay: w.overlay.as_ref(),
                                pending_accounts: &mut overlay_accts_buf,
                                pending_slots: &mut overlay_slots_buf,
                                pending_codes: &mut overlay_codes_buf,
                                acct_only_count: &mut overlay_acct_only_count,
                                deferred_count: &mut overlay_deferred_count,
                                published_codes: &mut published_overlay_codes,
                            });
                    #[cfg(not(feature = "rayon"))]
                    let overlay_arg: Option<&()> = None;
                    warmed_tx.apply(db, block.header.coinbase, overlay_arg)?
                }
                _ => {
                    #[cfg(feature = "rayon")]
                    let publish_overlay = warmed.is_some() && tx_idx + 1 < n_txs;
                    #[cfg(feature = "rayon")]
                    if publish_overlay {
                        touched_buf.accounts.clear();
                        touched_buf.slots.clear();
                        db.tx_touched = Some(std::mem::take(&mut touched_buf));
                    }
                    #[cfg(feature = "rayon")]
                    if let Some(warmed) = reusable {
                        warmed.read_ahead.arm(tx_idx);
                    }
                    let exec_res = Self::execute_tx_in_block(
                        tx,
                        tx_sender,
                        &block.header,
                        db,
                        vm_type,
                        base_blob_fee_per_gas,
                        &mut shared_stack_pool,
                        &mut shared_memory_pool,
                        &mut shared_initcode_pool,
                        &mut shared_substate_pool,
                        false,
                        false,
                        crypto,
                        evm_config,
                        chain_id,
                        stateless_validator,
                    );
                    #[cfg(feature = "rayon")]
                    if let Some(warmed) = reusable {
                        warmed.read_ahead.disarm(tx_idx);
                    }
                    #[cfg(feature = "rayon")]
                    if let Some(touched) = db.tx_touched.take() {
                        touched_buf = touched;
                    }
                    let report = exec_res?;
                    #[cfg(feature = "rayon")]
                    if let Some(warmed) = warmed.filter(|_| publish_overlay) {
                        // Track whether earlier deferred slot writes exist before appending this
                        // tx's updates; a `SELFDESTRUCT` flushes any prior deferred writes first
                        // in a separate commit ID so `slot_cid < clear_cid` ordering stays exact.
                        let mut any_destroyed = false;
                        // Deduplicate touched accounts and slots: a single contract call often
                        // invokes `get_account_mut` dozens of times on the same address.
                        if touched_buf.accounts.len() > 1 {
                            touched_buf.accounts.sort_unstable();
                            touched_buf.accounts.dedup();
                        }
                        let mut tx_has_destroy = false;
                        for &addr in &touched_buf.accounts {
                            if let Some(acct) = db.current_accounts_state.get(&addr)
                                && OverlayAccount::of(acct).destroyed
                            {
                                tx_has_destroy = true;
                                break;
                            }
                        }
                        if tx_has_destroy
                            && (!overlay_accts_buf.is_empty()
                                || !overlay_slots_buf.is_empty()
                                || !overlay_codes_buf.is_empty())
                        {
                            warmed.overlay.publish(
                                &overlay_accts_buf,
                                &overlay_slots_buf,
                                &overlay_codes_buf,
                            );
                            overlay_accts_buf.clear();
                            overlay_slots_buf.clear();
                            overlay_codes_buf.clear();
                            overlay_acct_only_count = 0;
                            overlay_deferred_count = 0;
                        }
                        for &addr in &touched_buf.accounts {
                            if let Some(acct) = db.current_accounts_state.get(&addr) {
                                let oa = OverlayAccount::of(acct);
                                any_destroyed |= oa.destroyed;
                                overlay_accts_buf.push((addr, oa));
                                // Only publish genuinely newly deployed/delegated bytecode, not
                                // pre-existing contract code already present in the parent store.
                                if acct.info.code_hash != *EMPTY_KECCAK_HASH
                                    && db.initial_accounts_state.get(&addr).is_none_or(|init| {
                                        init.info.code_hash != acct.info.code_hash
                                    })
                                    && !published_overlay_codes.contains(&acct.info.code_hash)
                                    && let Some(code) = db.codes.get(&acct.info.code_hash)
                                {
                                    published_overlay_codes.insert(acct.info.code_hash);
                                    overlay_codes_buf.push(code.clone());
                                }
                            }
                        }
                        if touched_buf.slots.len() > 1 {
                            touched_buf.slots.sort_unstable();
                            touched_buf.slots.dedup();
                        }
                        let mut slot_idx = 0;
                        while slot_idx < touched_buf.slots.len() {
                            let addr = touched_buf.slots[slot_idx].0;
                            let mut end = slot_idx + 1;
                            while end < touched_buf.slots.len() && touched_buf.slots[end].0 == addr
                            {
                                end += 1;
                            }
                            if let Some(acct) = db.current_accounts_state.get(&addr) {
                                for &(_, key) in &touched_buf.slots[slot_idx..end] {
                                    if let Some(&val) = acct.storage.get(&key) {
                                        overlay_slots_buf.push(((addr, key), val));
                                    }
                                }
                            }
                            slot_idx = end;
                        }
                        if !overlay_slots_buf.is_empty()
                            || !overlay_codes_buf.is_empty()
                            || any_destroyed
                        {
                            let force = any_destroyed
                                || overlay_deferred_count >= OVERLAY_MAX_DEFERRED_PUBLISHES
                                || overlay_slots_buf.len() >= OVERLAY_MAX_DEFERRED_SLOTS;
                            if warmed.overlay.try_publish_iter(
                                &overlay_accts_buf,
                                overlay_slots_buf.iter().copied(),
                                &overlay_codes_buf,
                                force,
                            ) {
                                overlay_accts_buf.clear();
                                overlay_slots_buf.clear();
                                overlay_codes_buf.clear();
                                overlay_acct_only_count = 0;
                                overlay_deferred_count = 0;
                            } else {
                                overlay_deferred_count += 1;
                            }
                        } else {
                            overlay_acct_only_count += 1;
                            if overlay_acct_only_count >= 16
                                || overlay_accts_buf.len() >= OVERLAY_MAX_DEFERRED_SLOTS
                            {
                                let force = overlay_deferred_count
                                    >= OVERLAY_MAX_DEFERRED_PUBLISHES
                                    || overlay_accts_buf.len() >= OVERLAY_MAX_DEFERRED_SLOTS;
                                if warmed.overlay.try_publish_iter(
                                    &overlay_accts_buf,
                                    std::iter::empty(),
                                    &[],
                                    force,
                                ) {
                                    overlay_accts_buf.clear();
                                    overlay_acct_only_count = 0;
                                    overlay_deferred_count = 0;
                                } else {
                                    overlay_deferred_count += 1;
                                }
                            }
                        }
                    }
                    (report, None)
                }
            };

            if let Some(warmed) = warmed {
                let next_executed = tx_idx + 1;
                warmed.executed.store(next_executed, Ordering::Release);
                #[cfg(feature = "rayon")]
                warmed
                    .read_ahead
                    .executed
                    .store(next_executed, Ordering::Release);
            }

            let tx_hash_for_breakdown = resolve_tx_hash();
            tx_gas_breakdowns.push(TxGasBreakdown::from_report(
                tx_idx,
                tx_hash_for_breakdown,
                &report,
            ));

            let remaining_txs = block.body.transactions.len().saturating_sub(tx_idx + 1);
            let flush_threshold = if remaining_txs <= 16 { 4 } else { 8 };
            if (queue_length.load(Ordering::Relaxed) == 0 && tx_since_last_flush >= flush_threshold)
                || tx_since_last_flush >= 24
            {
                LEVM::send_state_transitions_tx(&merkleizer, db, queue_length)?;
                tx_since_last_flush = 0;
            } else {
                tx_since_last_flush += 1;
            }

            // EIP-7778: gas_spent (POST-REFUND) for receipt cumulative_gas_used
            cumulative_gas_used += report.gas_spent;

            // EIP-8037 (Amsterdam+): block_gas_used = max(sum_regular, sum_state)
            // For pre-Amsterdam, state_gas_used is always 0 so gas_used == regular_gas.
            let tx_state_gas = report.state_gas_used;
            let tx_regular_gas = report.gas_used.saturating_sub(tx_state_gas);
            block_regular_gas_used = block_regular_gas_used.saturating_add(tx_regular_gas);
            block_state_gas_used = block_state_gas_used.saturating_add(tx_state_gas);

            if is_amsterdam {
                // Amsterdam+: block gas = max(regular_sum, state_sum)
                block_gas_used = block_regular_gas_used.max(block_state_gas_used);

                // DoS protection: early exit if either regular or state gas exceeds the limit.
                // Since block_gas_used = max(regular, state), if either component exceeds
                // the limit, we know the block is invalid and can safely reject without
                // violating EIP-8037 semantics.
                if block_regular_gas_used > block.header.gas_limit
                    || block_state_gas_used > block.header.gas_limit
                {
                    return Err(EvmError::Transaction(format!(
                        "Gas allowance exceeded: Block gas used overflow: \
                         block_gas_used {block_gas_used} > block_gas_limit {}",
                        block.header.gas_limit
                    )));
                }
            } else {
                block_gas_used = block_gas_used.saturating_add(report.gas_used);
            }

            let mut receipt = Receipt::new(
                tx.tx_type(),
                matches!(report.result, TxResult::Success),
                cumulative_gas_used,
                report.logs,
            );

            // For frame transactions, propagate payer and per-frame receipts
            if matches!(tx, Transaction::FrameTransaction(_)) {
                receipt.payer = report.payer_address;
                receipt.frame_receipts = frame_receipts_from(report.frame_results);
            }

            #[cfg(feature = "rayon")]
            if let Some(hasher) = receipts_hasher.as_mut() {
                hasher.push(tx_idx, receipt, precomputed_bloom);
            } else {
                receipts.push(receipt);
            }
            #[cfg(not(feature = "rayon"))]
            {
                let _ = precomputed_bloom;
                receipts.push(receipt);
            }
        }

        // EIP-7778 (Amsterdam+): block-level gas overflow check.
        // Per-tx checks are skipped for Amsterdam because block gas is computed
        // from pre-refund values; overflow can only be detected after execution.
        if is_amsterdam && block_gas_used > block.header.gas_limit {
            return Err(EvmError::Transaction(format!(
                "Gas allowance exceeded: Block gas used overflow: \
                 block_gas_used {block_gas_used} > block_gas_limit {}",
                block.header.gas_limit
            )));
        }

        // Close the streaming receipts input channel now so the background receipts worker
        // finishes hashing the tail concurrently with state flush + withdrawals below.
        #[cfg(feature = "rayon")]
        if let Some(hasher) = receipts_hasher.as_mut() {
            hasher.close_input();
        }

        #[cfg(feature = "perf_opcode_timings")]
        {
            let mut timings = OPCODE_TIMINGS.lock().expect("poison");
            timings.inc_tx_count(n_txs);
            timings.inc_block_count();
            ::tracing::info!("{}", timings.info_pretty());
            let precompiles_timings = PRECOMPILES_TIMINGS.lock().expect("poison");
            ::tracing::info!("{}", precompiles_timings.info_pretty());
        }

        if warmed.is_some() {
            ::tracing::debug!(
                block = block.header.number,
                transactions = n_txs,
                reused = reused_txs,
                "Reused warmed transactions"
            );
        }

        // Always flush the tail of the transaction loop immediately so the concurrent merkleizer
        // starts hashing the last batch while withdrawals + requests run below.
        LEVM::send_state_transitions_tx(&merkleizer, db, queue_length)?;

        // Set BAL index for post-execution phase (withdrawals + requests); see the
        // ordering note on the sequential path above.
        if is_amsterdam {
            let post_tx_index =
                u32::try_from(block.body.transactions.len() + 1).unwrap_or(u32::MAX);
            db.set_bal_index(post_tx_index);

            // Record ALL withdrawal recipients for BAL per EIP-7928
            if let Some(withdrawals) = &block.body.withdrawals
                && let Some(recorder) = db.bal_recorder_mut()
            {
                recorder.extend_touched_addresses(withdrawals.iter().map(|w| w.address));
            }
        }

        // Withdrawals precede the request system calls; see the ordering note on the
        // sequential path above.
        if let Some(withdrawals) = &block.body.withdrawals {
            Self::process_withdrawals(db, withdrawals)?;
        }

        // Run the DB-mutating system request calls (EIP-7002 / EIP-7251 / EIP-8282) BEFORE
        // joining `receipts_hasher.finish()` so we can send the final state transition batch
        // and drop `merkleizer` immediately — letting the concurrent merkleizer begin its
        // `FinishRouting` + `CollectState` drain while receipts-root hashing finishes.
        let system_requests = match vm_type {
            VMType::L1 => extract_system_requests_levm(db, &block.header, vm_type, crypto)?,
            VMType::L2(_) => None,
        };
        LEVM::send_state_transitions_tx(&merkleizer, db, queue_length)?;
        drop(merkleizer);

        #[cfg(feature = "rayon")]
        let precomputed_receipts_root_and_bloom = if let Some(hasher) = receipts_hasher {
            let (hashed_receipts, root, bloom) = hasher.finish().ok_or_else(|| {
                EvmError::Custom("streaming receipts hasher worker failed".to_string())
            })?;
            receipts = hashed_receipts;
            Some((root, bloom))
        } else {
            None
        };
        #[cfg(not(feature = "rayon"))]
        let precomputed_receipts_root_and_bloom = None;

        let requests = match system_requests {
            Some(sys) => finish_all_requests_levm(sys, &receipts, &chain_config)?,
            None => Default::default(),
        };

        // Extract BAL if recording was enabled
        let bal = db.take_bal();

        Ok((
            BlockExecutionResult {
                receipts,
                requests,
                block_gas_used,
                // cumulative_gas_used is accumulated as += report.gas_spent (post-refund).
                burned_fees: is_lstar
                    .then(|| lstar_burned_fees(&chain_config, &block.header, cumulative_gas_used)),
                tx_gas_breakdowns,
                precomputed_receipts_root_and_bloom,
            },
            bal,
        ))
    }

    ///
    /// For each account in the BAL, extracts the **final** post-block state
    /// (highest `block_access_index` entry per field) and builds an AccountUpdate.
    /// State comes entirely from the BAL — no execution needed.
    #[cfg(feature = "rayon")]
    fn bal_to_account_updates(
        bal: &BlockAccessList,
        store: &dyn Database,
    ) -> Result<Vec<AccountUpdate>, EvmError> {
        use ethrex_common::types::AccountInfo;

        let mut updates = Vec::new();

        // Batch prefetch all accounts with writes so per-account lookups are cache hits
        let write_addrs: Vec<Address> = bal
            .accounts()
            .iter()
            .filter(|ac| {
                !ac.balance_changes.is_empty()
                    || !ac.nonce_changes.is_empty()
                    || !ac.code_changes.is_empty()
                    || !ac.storage_changes.is_empty()
            })
            .map(|ac| ac.address)
            .collect();
        // Best-effort: the loop below reads every account it needs through
        // `get_account_state`, so a failed warm costs cache hits and nothing else.
        // Propagating it here would let a prefetch turn into a block-processing error.
        let _ = store.prefetch_accounts(&write_addrs);

        for acct_changes in bal.accounts() {
            let addr = acct_changes.address;

            // Skip accounts with only reads and no writes
            let has_writes = !acct_changes.balance_changes.is_empty()
                || !acct_changes.nonce_changes.is_empty()
                || !acct_changes.code_changes.is_empty()
                || !acct_changes.storage_changes.is_empty();
            if !has_writes {
                continue;
            }

            // Load pre-state for unchanged fields (cache hit after prefetch)
            let prestate = store
                .get_account_state(addr)
                .map_err(|e| EvmError::Custom(format!("bal_to_account_updates: {e}")))?;

            // Final balance: last entry (highest index) or prestate
            let balance = acct_changes
                .balance_changes
                .last()
                .map(|c| c.post_balance)
                .unwrap_or(prestate.balance);

            // Final nonce: last entry or prestate
            let nonce = acct_changes
                .nonce_changes
                .last()
                .map(|c| c.post_nonce)
                .unwrap_or(prestate.nonce);

            // Final code: last entry or prestate. If the final code_hash matches prestate
            // (e.g. an authority switched delegation A -> B -> A within the block), omit
            // the redundant bytecode write to match single-flush sequential execution.
            let (code_hash, code) = if let Some(c) = acct_changes.code_changes.last() {
                let (ch, code) = code_from_bal(&c.new_code);
                if ch == prestate.code_hash {
                    (ch, None)
                } else {
                    (ch, code)
                }
            } else {
                (prestate.code_hash, None)
            };

            // Storage: per slot, last entry (highest index)
            let mut added_storage = SeededHashMap::with_capacity_and_hasher(
                acct_changes.storage_changes.len(),
                Default::default(),
            );
            for slot_change in &acct_changes.storage_changes {
                if let Some(last) = slot_change.slot_changes.last() {
                    let key = ethrex_common::utils::u256_to_h256(slot_change.slot);
                    added_storage.insert(key, last.post_value);
                }
            }

            // Detect account removal (EIP-161): post-state empty but pre-state existed
            let post_empty = balance.is_zero() && nonce == 0 && code_hash == *EMPTY_KECCAK_HASH;
            let pre_empty = prestate.balance.is_zero()
                && prestate.nonce == 0
                && prestate.code_hash == *EMPTY_KECCAK_HASH;
            let removed = post_empty && !pre_empty;

            let balance_changed = acct_changes
                .balance_changes
                .last()
                .is_some_and(|c| c.post_balance != prestate.balance);
            let nonce_changed = acct_changes
                .nonce_changes
                .last()
                .is_some_and(|c| c.post_nonce != prestate.nonce);
            let code_changed = code_hash != prestate.code_hash;
            let acc_info_updated = balance_changed || nonce_changed || code_changed;

            if !removed && !acc_info_updated && added_storage.is_empty() {
                continue;
            }

            let info = if acc_info_updated {
                Some(AccountInfo {
                    code_hash,
                    balance,
                    nonce,
                })
            } else {
                None
            };

            let update = AccountUpdate {
                address: addr,
                removed,
                info,
                code,
                added_storage,
                // EIP-6780 restricts SELFDESTRUCT to the creation tx, so
                // cross-tx storage wipes can't happen. For the rare same-tx
                // destroy+recreate case at a reused address, EIP-7928 records
                // individual slot zeroing in storage_changes (each old slot → 0),
                // so `added_storage` already contains those zeroed entries and
                // the trie update is correct without setting removed_storage.
                removed_storage: false,
            };
            updates.push(update);
        }

        Ok(updates)
    }

    /// Validates a system phase the per-tx shadow recorder doesn't cover, against
    /// `phase_bal`, the BAL that phase's own recorder built. Every canonical entry must
    /// be in the supplied BAL with matching values, and nothing may be declared at
    /// `phase_idx` that the phase didn't do. The state root can't catch a mismatch:
    /// the parallel merkleizer derives it from the supplied BAL.
    #[cfg(feature = "rayon")]
    fn validate_bal_covers(
        cache: &CacheDB,
        phase_bal: &BlockAccessList,
        bal: &BlockAccessList,
        index: &BalAddressIndex,
        phase: &str,
        phase_idx: u32,
    ) -> Result<(), EvmError> {
        // No SYSTEM_ADDRESS exemption: the recorder already drops it inside system calls,
        // so it only reaches `phase_bal` when something else changed it.
        for canon in phase_bal.accounts() {
            let addr = canon.address;
            let Some(supplied) = index
                .addr_to_idx
                .get(&addr)
                .and_then(|i| bal.accounts().get(*i))
            else {
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: account {addr:?} was accessed during {phase} \
                     but is missing from BAL"
                )));
            };

            // By value, not membership, so a write demoted to a read is caught.
            for canon_slot in &canon.storage_changes {
                let slot = canon_slot.slot;
                let supplied_changes = supplied
                    .storage_changes
                    .binary_search_by(|sc| sc.slot.cmp(&slot))
                    .ok()
                    .and_then(|i| supplied.storage_changes.get(i))
                    .map(|sc| sc.slot_changes.as_slice())
                    .unwrap_or_default();
                for canon_change in &canon_slot.slot_changes {
                    let idx = canon_change.block_access_index;
                    match find_exact_change_storage(supplied_changes, idx) {
                        Some(v) if v == canon_change.post_value => {}
                        Some(v) => {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed: account {addr:?} storage slot {slot} \
                                 was written during {phase} to {} but the BAL declares {v} \
                                 at index {idx}",
                                canon_change.post_value
                            )));
                        }
                        None => {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed: account {addr:?} storage slot {slot} \
                                 was written during {phase} to {} but the BAL declares no \
                                 change at index {idx}",
                                canon_change.post_value
                            )));
                        }
                    }
                }
            }

            for canon_change in &canon.balance_changes {
                let idx = canon_change.block_access_index;
                let expected = canon_change.post_balance;
                if find_exact_change_balance(&supplied.balance_changes, idx) != Some(expected) {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: account {addr:?} balance changed to {expected} \
                         during {phase} but the BAL declares no matching change at index {idx}"
                    )));
                }
            }
            for canon_change in &canon.nonce_changes {
                let idx = canon_change.block_access_index;
                let expected = canon_change.post_nonce;
                if find_exact_change_nonce(&supplied.nonce_changes, idx) != Some(expected) {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: account {addr:?} nonce changed to {expected} \
                         during {phase} but the BAL declares no matching change at index {idx}"
                    )));
                }
            }
            for canon_change in &canon.code_changes {
                let idx = canon_change.block_access_index;
                if find_exact_change_code(&supplied.code_changes, idx)
                    != Some(&canon_change.new_code)
                {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: account {addr:?} code changed during {phase} \
                         but the BAL declares no matching change at index {idx}"
                    )));
                }
            }

            // A read shows up as a change if a later transaction writes the slot.
            for &slot in &canon.storage_reads {
                if supplied.storage_reads.binary_search(&slot).is_err()
                    && supplied
                        .storage_changes
                        .binary_search_by(|sc| sc.slot.cmp(&slot))
                        .is_err()
                {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: storage slot {slot} of account {addr:?} was \
                         read during {phase} but is missing from BAL"
                    )));
                }
            }
        }

        // Nothing extra at the phase's own index: a no-op change there matches the
        // cache, so `validate_bal_withdrawal_index` alone accepts it.
        let canonical: SeededHashMap<Address, &AccountChanges> = phase_bal
            .accounts()
            .iter()
            .map(|a| (a.address, a))
            .collect();
        for supplied in bal.accounts() {
            let addr = supplied.address;
            let canon = canonical.get(&addr).copied();
            for sc in &supplied.storage_changes {
                if find_exact_change_storage(&sc.slot_changes, phase_idx).is_none() {
                    continue;
                }
                let declared_canonically = canon.is_some_and(|c| {
                    c.storage_changes
                        .binary_search_by(|cs| cs.slot.cmp(&sc.slot))
                        .ok()
                        .and_then(|i| c.storage_changes.get(i))
                        .is_some_and(|cs| {
                            find_exact_change_storage(&cs.slot_changes, phase_idx).is_some()
                        })
                });
                if !declared_canonically {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: account {addr:?} declares a storage change \
                         for slot {} at index {phase_idx} but {phase} did not write it",
                        sc.slot
                    )));
                }
            }
            if find_exact_change_balance(&supplied.balance_changes, phase_idx).is_some()
                && canon.is_none_or(|c| {
                    find_exact_change_balance(&c.balance_changes, phase_idx).is_none()
                })
            {
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: account {addr:?} declares a balance change at \
                     index {phase_idx} but {phase} did not change its balance"
                )));
            }
            if find_exact_change_nonce(&supplied.nonce_changes, phase_idx).is_some()
                && canon
                    .is_none_or(|c| find_exact_change_nonce(&c.nonce_changes, phase_idx).is_none())
            {
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: account {addr:?} declares a nonce change at \
                     index {phase_idx} but {phase} did not change its nonce"
                )));
            }
            if find_exact_change_code(&supplied.code_changes, phase_idx).is_some()
                && canon
                    .is_none_or(|c| find_exact_change_code(&c.code_changes, phase_idx).is_none())
            {
                return Err(EvmError::Custom(format!(
                    "BAL validation failed: account {addr:?} declares a code change at \
                     index {phase_idx} but {phase} did not change its code"
                )));
            }
        }

        // Backstop from the cache, independent of the recorder. The cache is seeded, so a
        // rejection names the lowest offending account and slot.
        first_failure_by_key(cache, |addr, acct| {
            if *addr == SYSTEM_ADDRESS {
                return Ok(());
            }
            let supplied = match index
                .addr_to_idx
                .get(addr)
                .and_then(|i| bal.accounts().get(*i))
            {
                Some(a) => a,
                // Cached storage means a real access; info-only probes load no slots.
                None if !acct.storage.is_empty() => {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: account {addr:?} was accessed during {phase} \
                         but is missing from BAL"
                    )));
                }
                None => return Ok(()),
            };
            // storage_reads is strictly ascending, as at the per-tx check; binary
            // search fails closed on an unsorted list, so release stays sound.
            debug_assert!(
                supplied.storage_reads.windows(2).all(|w| w[0] < w[1]),
                "storage_reads must be strictly ascending for binary_search"
            );
            first_failure_by_key(&acct.storage, |key, _| {
                let slot = ethrex_common::BigEndianHash::into_uint(key);
                if supplied.storage_reads.binary_search(&slot).is_err()
                    && supplied
                        .storage_changes
                        .binary_search_by(|sc| sc.slot.cmp(&slot))
                        .is_err()
                {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed: storage slot {slot} of account {addr:?} was \
                         read during {phase} but is missing from BAL"
                    )));
                }
                Ok(())
            })
        })
    }

    /// Eager BAL prefix seed — used only by the outer DB path (parallel-execution
    /// fallback recovery and post-tx outer seed before request extraction).
    /// Per-tx parallel execution uses `LazyBalCursor` in `execute_block_parallel`;
    /// see also `seed_one_address_info_from_bal` and `seed_one_storage_slot_from_bal`
    /// in `ethrex_levm::db::gen_db`.
    ///
    /// Pre-seed a GeneralizedDatabase with BAL-derived state for a specific tx.
    ///
    /// For each BAL-modified account, applies accumulated diffs with
    /// `block_access_index <= max_idx` on top of the loaded pre-block state.
    /// This matches geth's approach: each parallel tx sees the state as if
    /// all previous txs had already executed (via BAL intermediate values).
    ///
    /// `max_idx` is the BAL block_access_index of the last tx whose effects
    /// should be visible. BAL indexing: 0 = system calls, 1 = tx 0, 2 = tx 1, ...
    /// For tx at index `i`, pass `max_idx = i` (diffs with index <= i = system + txs 0..i-1).
    #[cfg(feature = "rayon")]
    fn seed_db_from_bal(
        db: &mut GeneralizedDatabase,
        bal: &BlockAccessList,
        max_idx: u32,
        accounts_by_min_index: &[(u32, usize)],
    ) -> Result<(), EvmError> {
        let end = accounts_by_min_index.partition_point(|(min_idx, _)| *min_idx <= max_idx);
        let bal_accounts = bal.accounts();
        for &(_, acct_idx) in &accounts_by_min_index[..end] {
            seed_one_address_info_from_bal(db, bal, acct_idx, max_idx)
                .map_err(|e| EvmError::Custom(format!("seed_db_from_bal: {e}")))?;

            let acct_changes = &bal_accounts[acct_idx];
            if acct_changes.storage_changes.is_empty() {
                continue;
            }
            let any_storage = acct_changes.storage_changes.iter().any(|sc| {
                sc.slot_changes
                    .first()
                    .is_some_and(|c| c.block_access_index <= max_idx)
            });
            if !any_storage {
                continue;
            }
            let addr = acct_changes.address;
            if !db.current_accounts_state.contains_key(&addr) {
                db.get_account(addr)
                    .map_err(|e| EvmError::Custom(format!("seed storage: {e}")))?;
            }
            let acc = db
                .get_account_mut(addr)
                .map_err(|e| EvmError::Custom(format!("seed storage mut: {e}")))?;
            for sc in &acct_changes.storage_changes {
                if let Some(value) = post_value_at_or_before(sc, max_idx) {
                    acc.storage
                        .insert(ethrex_common::utils::u256_to_h256(sc.slot), value);
                }
            }
        }
        Ok(())
    }

    /// Execute block transactions in parallel using BAL-derived state.
    /// Only called for Amsterdam+ blocks when the header BAL is available.
    ///
    /// Each tx runs independently on its own database pre-seeded with BAL
    /// intermediate state (geth-style). State for the merkleizer comes from
    /// `bal_to_account_updates`, not from tx execution.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn execute_block_parallel(
        block: &Block,
        txs_with_sender: &[(&Transaction, Address)],
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        bal: Arc<BlockAccessList>,
        merkleizer: Option<&Sender<Vec<AccountUpdate>>>,
        queue_length: &AtomicUsize,
        system_seed: Arc<CacheDB>,
        pre_block_bal: &BlockAccessList,
        crypto: &dyn Crypto,
        validation_index: Arc<BalAddressIndex>,
        stateless_validator: Option<&dyn StatelessValidator>,
        tx_cache: Option<&BlockTxCache>,
    ) -> Result<
        (
            Vec<Receipt>,
            u64,
            SeededHashSet<(Address, H256)>,
            SeededHashSet<Address>,
            Vec<TxGasBreakdown>,
        ),
        EvmError,
    > {
        let store = db.store.clone();
        let header = &block.header;
        let n_txs = txs_with_sender.len();
        // BAL-seeded parallel execution is only reachable on Amsterdam+ (callers
        // gate on is_amsterdam before providing a header BAL). We recompute the
        // flag here to gate the 2D inclusion check explicitly, keeping the
        // invariant checkable rather than implicit.
        let chain_config = store.get_chain_config()?;
        let is_amsterdam = chain_config.is_amsterdam_activated(header.timestamp);
        // Block-invariant EVM config + chain id, computed once and shared across the
        // parallel workers (both are `Copy` + `Send`/`Sync`).
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
        let chain_id = chain_config.chain_id;
        // Block-invariant base blob fee, computed once and shared across workers.
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;
        debug_assert!(
            is_amsterdam,
            "execute_block_parallel invoked on non-Amsterdam block"
        );

        // 1. Convert BAL → AccountUpdates and send to merkleizer (single batch).
        // Skipped when the caller merkleizes optimistically from the input BAL; the
        // conversion is then redundant work (and does pre-state reads we don't need).
        if let Some(merkleizer) = merkleizer {
            let account_updates = Self::bal_to_account_updates(&bal, store.as_ref())?;
            store.record_block_writes(&account_updates);
            // Increment before sending so the merkleizer consumer can never observe the message
            // and `fetch_sub(1)` before the producer increments `queue_length`.
            queue_length.fetch_add(1, Ordering::AcqRel);
            if let Err(e) = merkleizer.send(account_updates) {
                queue_length.fetch_sub(1, Ordering::Relaxed);
                return Err(EvmError::Custom(format!("merkleizer send failed: {e}")));
            }
        }

        // Build a checklist of all BAL storage_reads. Entries are removed as they
        // are actually read during execution phases. Anything left over is extraneous.
        let mut unread_storage_reads: SeededHashSet<(Address, H256)> = Default::default();
        // Build a checklist of BAL "pure-access" accounts: entries with no mutations
        // and no storage reads. These must be accessed via load_account during execution.
        let mut unaccessed_pure_accounts: SeededHashSet<Address> = Default::default();
        for acct in bal.accounts() {
            for &slot in &acct.storage_reads {
                let key = ethrex_common::utils::u256_to_h256(slot);
                unread_storage_reads.insert((acct.address, key));
            }
            let is_pure = acct.storage_changes.is_empty()
                && acct.storage_reads.is_empty()
                && acct.balance_changes.is_empty()
                && acct.nonce_changes.is_empty()
                && acct.code_changes.is_empty();
            if is_pure {
                unaccessed_pure_accounts.insert(acct.address);
            }
        }

        // Mark pure-access accounts that were touched during system calls, per the
        // recorder: `system_seed` also holds unrecorded internal loads.
        // EIP-7928: SYSTEM_ADDRESS is excluded from BAL entries created by system calls
        // (only user-tx touches legitimize it). Keep it in `unaccessed_pure_accounts` so a
        // BAL that carries a bare SYSTEM_ADDRESS entry without a corresponding user-tx
        // touch is rejected as extraneous.
        for canon in pre_block_bal.accounts() {
            if canon.address == SYSTEM_ADDRESS {
                continue;
            }
            unaccessed_pure_accounts.remove(&canon.address);
        }

        // Mark storage reads that occurred during system calls (prepare_block).
        unread_storage_reads.retain(|(addr, key)| {
            !system_seed
                .get(addr)
                .is_some_and(|a| a.storage.contains_key(key))
        });

        // Already-owned Arcs from the caller; per-thread/per-tx uses below are pointer clones.
        let arc_bal = bal;
        let arc_idx = validation_index;

        // 2. Execute all txs in parallel (embarrassingly parallel, BAL-seeded).
        //    BAL validation runs INSIDE the par_iter closure (parallel) but its
        //    errors are deferred, in the shared `EarliestBalError`, so the
        //    post-par_iter gas-limit check still takes priority (GAS_USED_OVERFLOW
        //    must beat BAL mismatch on blocks exceeding the gas limit; the BAL is
        //    built assuming rejected txs, so miner balance in the BAL won't match
        //    execution that ran all txs).
        //
        //    The closure also precomputes the small (Vec<(Address, H256)>,
        //    Vec<Address>) inputs needed to update the shared
        //    `unread_storage_reads` / `unaccessed_pure_accounts` sets, so the
        //    serial pass after par_iter is just hash-set ops; current_state
        //    and codes never cross the rayon boundary.
        type TxExecResult = (
            usize,
            TxType,
            ExecutionReport,
            SeededHashSet<Address>, // accessed_accounts tracker (coarse)
            Vec<(Address, H256)>,   // reads_satisfied: (addr, slot) loaded during this tx
            Vec<Address>,           // destroyed: accounts selfdestructed during this tx
        );

        // Ordered gas admission (step 3 below) can only reject a block once every
        // transaction has been executed and its report retained. Two checks make an
        // over-limit block cheap to reject, and both hold for any block that could be
        // valid.
        //
        // Before any execution: the transactions' minimum gas alone may already rule
        // the block out.
        check_minimum_block_work(
            txs_with_sender.iter().map(|(tx, sender)| (*tx, *sender)),
            chain_config.fork(header.timestamp),
            header.gas_limit,
        )?;

        // During execution: stop starting transactions once the finished ones are over
        // the gas limit, which bounds both the work done and the reports retained.
        let completed_gas = CompletedGas::default();

        // Once a transaction fails BAL validation, the block is rejected with its error
        // and nothing a later transaction does changes that, so later ones are
        // executed (the gas-limit stop above needs their gas) but not validated.
        let earliest_bal_error = EarliestBalError::default();

        // LPT (longest-processing-time-first) scheduling: dispatch higher gas-limit txs first so
        // heavy txs never straggle at the tail, and reuse per-worker stack/memory/initcode pools
        // via `map_init` instead of allocating and zeroing 32 KiB stacks on every transaction.
        let mut tx_order: Vec<usize> = (0..n_txs).collect();
        tx_order.sort_unstable_by(|&a, &b| {
            txs_with_sender[b]
                .0
                .gas_limit()
                .cmp(&txs_with_sender[a].0.gas_limit())
        });

        let exec_results: Result<Vec<TxExecResult>, EvmError> = tx_order
            .into_par_iter()
            .map_init(
                || {
                    (
                        Vec::with_capacity(8),
                        Vec::with_capacity(1),
                        Vec::new(),
                        None::<Substate>,
                    )
                },
                |(stack_pool, memory_pool, initcode_pool, substate_pool),
                 tx_idx|
                 -> Result<TxExecResult, EvmError> {
                    completed_gas.check(header.gas_limit)?;
                    let (tx, sender) = &txs_with_sender[tx_idx];
                    // Small capacity hint — per-tx DBs materialize only touched accounts via lazy_bal cursor.
                    let mut tx_db = GeneralizedDatabase::new_with_shared_base_and_capacity(
                        store.clone(),
                        system_seed.clone(),
                        32,
                    );
                    tx_db.lazy_bal = Some(LazyBalCursor {
                        bal: arc_bal.clone(),
                        bal_index: u32::try_from(tx_idx + 1).unwrap_or(u32::MAX),
                        index: arc_idx.clone(),
                    });

                    // Enable accessed_accounts tracker (coarse) for `unaccessed_pure_accounts`
                    // diagnostics. Safe to over-report: used only to REMOVE entries from a
                    // extraneous-entry checklist.
                    tx_db.accessed_accounts = Some(SeededHashSet::with_capacity_and_hasher(
                        16,
                        Default::default(),
                    ));

                    // Enable a shadow BAL recorder on this per-tx db. The recorder is gated
                    // at the same gas-check points as the builder path, giving us an exact
                    // EIP-7928 access signal (missing-account and missing-storage-read
                    // detection). Per-tx recorder — no cross-task contention.
                    tx_db.enable_bal_recording();
                    let bal_index = u32::try_from(tx_idx + 1).unwrap_or(u32::MAX);
                    tx_db.set_bal_index(bal_index);
                    // Record tx sender for BAL. The recipient is recorded when the prepare
                    // region loads it (default_hook), per the EIP-7928 v7.1.0 update: an
                    // EIP-7702 auth halt before the recipient load must exclude it.
                    if let Some(recorder) = tx_db.bal_recorder_mut() {
                        recorder.record_touched_address(*sender);
                    }

                    let report = LEVM::execute_tx_in_block(
                        tx,
                        *sender,
                        header,
                        &mut tx_db,
                        vm_type,
                        base_blob_fee_per_gas,
                        stack_pool,
                        memory_pool,
                        initcode_pool,
                        substate_pool,
                        false,
                        false,
                        crypto,
                        evm_config,
                        chain_id,
                        stateless_validator,
                    )?;
                    let mut report = report;

                    // Block validation builds receipts from `logs` and never reads the
                    // top-level return data, so holding it until the collect below would
                    // retain a per-transaction buffer nothing downstream consumes.
                    report.output = Bytes::new();

                    // Same regular/state split as the ordered admission loop below.
                    completed_gas.record(
                        report.gas_used.saturating_sub(report.state_gas_used),
                        report.state_gas_used,
                        header.gas_limit,
                    )?;

                    let current_state = std::mem::take(&mut tx_db.current_accounts_state);
                    let codes = std::mem::take(&mut tx_db.codes);
                    let mut tracked = tx_db.accessed_accounts.take().unwrap_or_default();
                    // `tx_initial` maps each genuinely-written slot to its start-of-tx
                    // value (see `take_tx_initial_storage`). It serves the storage checks two
                    // ways: its keys are the written slots, and its values are the seeded
                    // pre-state the validator would otherwise re-read from the store. The
                    // recorder already stores it as a map of this type, so it is moved out here
                    // (no per-tx rebuild).
                    let (shadow_touched, shadow_reads, tx_initial) = tx_db
                        .bal_recorder
                        .take()
                        .map(|mut r| {
                            (
                                r.take_touched_addresses(),
                                r.take_storage_reads(),
                                r.take_tx_initial_storage(),
                            )
                        })
                        .unwrap_or_default();
                    // Genuine pure reads = observed reads minus written slots. A slot read
                    // then written stays in `shadow_reads` (the recorder promotes it only in
                    // `build()`, which the shadow path skips) and SSTORE always records an
                    // implicit read — so this subtraction is required for correctness, not
                    // just efficiency: without it a written slot would be treated as a pure
                    // read and its BAL entry skipped. The execution->BAL check skips the
                    // DB-backed seeded lookup for genuine reads: a read never diverges from
                    // its pre-tx value, so there is nothing to validate.
                    let pure_reads: SeededHashSet<(Address, U256)> = shadow_reads
                        .iter()
                        .copied()
                        .filter(|k| !tx_initial.contains_key(k))
                        .collect();

                    // Precompute the per-tx inputs the serial pass uses to update
                    // the shared unread_storage_reads set. Selfdestruct clears
                    // storage from the final state, so a destroyed account's
                    // slots are no longer visible in `current_state`. That does
                    // NOT mean every BAL storage_reads entry for the account is
                    // legitimate: a phantom (never-read) declared read must
                    // still be rejected. Only slots the shadow recorder actually
                    // observed (`shadow_reads`, the EIP-7928 access authority)
                    // are folded into `reads_satisfied` below, once `destroyed`
                    // is populated.
                    // Rough avg storage slots per touched account; over-allocation
                    // is cheap compared to 2-3 reallocations on the hot path.
                    let mut reads_satisfied: Vec<(Address, H256)> =
                        Vec::with_capacity(current_state.len() * 4);
                    // `destroyed` stays empty on the typical block (selfdestruct
                    // is rare post-EIP-6780), so `Vec::new()` (no allocation) is
                    // optimal here.
                    let mut destroyed: Vec<Address> = Vec::new();
                    for (addr, acct) in &current_state {
                        if matches!(
                            acct.status,
                            AccountStatus::Destroyed | AccountStatus::DestroyedModified
                        ) {
                            destroyed.push(*addr);
                        } else {
                            for key in acct.storage.keys() {
                                reads_satisfied.push((*addr, *key));
                            }
                        }
                    }
                    // A destroyed account's genuinely-read slots (per the shadow
                    // recorder) still satisfy their BAL storage_reads entry even
                    // though the storage itself is gone from `current_state`. A
                    // slot the BAL merely *declares* as read but this tx never
                    // actually touched is deliberately left unsatisfied here: it
                    // stays in `unread_storage_reads` and is rejected by the
                    // leftover-reads check as a phantom read.
                    for (addr, slot) in &shadow_reads {
                        if destroyed.contains(addr) {
                            reads_satisfied
                                .push((*addr, ethrex_common::utils::u256_to_h256(*slot)));
                        }
                    }

                    // Run BAL validation inline. Errors are DEFERRED: held in the shared
                    // `earliest_bal_error` so the serial gas-limit check below still
                    // takes priority, and skipped once an earlier transaction has failed,
                    // since the block is rejected with that one's error. Borrow
                    // current_state / codes during the validation closure, then drop
                    // them before returning so they don't cross the rayon boundary.
                    let deferred_bal_err: Option<EvmError> = (|| -> Result<(), EvmError> {
                        if earliest_bal_error.precedes(tx_idx) {
                            return Ok(());
                        }
                        let bal_idx = u32::try_from(tx_idx + 1).unwrap_or(u32::MAX);
                        let seed_idx = u32::try_from(tx_idx).unwrap_or(u32::MAX);
                        Self::validate_tx_execution(
                            bal_idx,
                            seed_idx,
                            &current_state,
                            &codes,
                            &arc_bal,
                            &arc_idx,
                            &system_seed,
                            &store,
                            &pure_reads,
                            &tx_initial,
                        )
                        .map_err(|e| match e {
                            // A store failure during validation is infrastructure, not a
                            // consensus mismatch — surface it as EvmError::DB so it isn't
                            // mislabelled "BAL validation failed".
                            BalValidationError::Database(msg) => {
                                EvmError::DB(format!("BAL validation for tx {tx_idx}: {msg}"))
                            }
                            BalValidationError::Mismatch(msg) => EvmError::Custom(format!(
                                "BAL validation failed for tx {tx_idx}: {msg}"
                            )),
                        })?;

                        // EIP-7928 (Group B): missing-access detection via shadow recorder.
                        for addr in &shadow_touched {
                            if !arc_idx.addr_to_idx.contains_key(addr) {
                                return Err(EvmError::Custom(format!(
                                    "BAL validation failed for tx {tx_idx}: account {addr:?} was \
                                 accessed during execution but is missing from BAL"
                                )));
                            }
                        }
                        for (addr, slot) in &shadow_reads {
                            let Some(&bal_acct_idx) = arc_idx.addr_to_idx.get(addr) else {
                                // Already caught by the touched-address check above.
                                continue;
                            };
                            let acct = &arc_bal.accounts()[bal_acct_idx];
                            let in_changes = acct
                                .storage_changes
                                .binary_search_by(|sc| sc.slot.cmp(slot))
                                .is_ok();
                            // storage_reads is validated strictly-ascending, so binary search
                            // (matches storage_changes above) instead of a linear scan. The
                            // import path doesn't call `validate_ordering`, so assert the
                            // precondition in debug builds; `binary_search` fails closed on
                            // an unsorted list (it can only miss a present slot -> over-reject,
                            // never accept a missing one), so release stays sound regardless.
                            debug_assert!(
                                acct.storage_reads.windows(2).all(|w| w[0] < w[1]),
                                "storage_reads must be strictly ascending for binary_search"
                            );
                            let in_reads = acct.storage_reads.binary_search(slot).is_ok();
                            if !in_changes && !in_reads {
                                return Err(EvmError::Custom(format!(
                                    "BAL validation failed for tx {tx_idx}: storage slot {slot} of \
                                 account {addr:?} was read during execution but is missing from \
                                 BAL (no storage_changes or storage_reads entry)"
                                )));
                            }
                        }
                        Ok(())
                    })()
                    .err();
                    if let Some(err) = deferred_bal_err {
                        earliest_bal_error.record(tx_idx, err);
                    }

                    drop(current_state);
                    drop(codes);

                    // The shadow BAL recorder's touched addresses are ethrex's exact
                    // EELS `account_reads` analog: an address is recorded here iff EELS
                    // would add it to `account_reads` (e.g. a CREATE target read by
                    // `is_account_alive` before an OOG state-gas charge). The coarse
                    // `accessed_accounts` tracker only sees `load_account` calls, which
                    // can miss such a target when the frame OOGs before materializing it.
                    // Fold the recorder touches into `tracked` so the pure-access
                    // checklist is reduced by everything ethrex legitimately accessed.
                    tracked.extend(shadow_touched.iter().copied());

                    Ok((
                        tx_idx,
                        tx.tx_type(),
                        report,
                        tracked,
                        reads_satisfied,
                        destroyed,
                    ))
                },
            )
            .collect();

        let mut exec_results = exec_results?;

        // Required, not defensive: transactions are dispatched in `tx_order`
        // (highest gas limit first), and the indexed parallel iterator collects
        // results in that dispatch order, not in block order. This sort restores
        // block order, which the gas-limit checks, receipts and BAL validation
        // below depend on. Do not remove it.
        exec_results.sort_unstable_by_key(|(idx, _, _, _, _, _)| *idx);

        // 3. Gas limit check — must happen BEFORE BAL validation errors so that
        //    blocks exceeding the gas limit produce GAS_USED_OVERFLOW instead of
        //    a BAL mismatch error. EIP-8037 PR #2703: also enforce the per-tx
        //    2D inclusion check against running block totals.
        let mut block_regular_gas_used = 0_u64;
        let mut block_state_gas_used = 0_u64;
        let mut tx_gas_breakdowns: Vec<TxGasBreakdown> = Vec::with_capacity(exec_results.len());
        for (tx_idx, _, report, _, _, _) in &exec_results {
            let (tx, _tx_sender) = txs_with_sender
                .get(*tx_idx)
                .ok_or_else(|| EvmError::Custom(format!("tx index {tx_idx} out of bounds")))?;
            if is_amsterdam {
                check_2d_gas_allowance(
                    tx,
                    block_regular_gas_used,
                    block_state_gas_used,
                    header.gas_limit,
                )?;
            }

            let tx_hash = tx_cache.map_or_else(
                || tx.hash(crypto),
                |cache| cache.tx_hash_at(&block.body.transactions, *tx_idx, crypto),
            );
            tx_gas_breakdowns.push(TxGasBreakdown::from_report(*tx_idx, tx_hash, report));

            let tx_state_gas = report.state_gas_used;
            let tx_regular_gas = report.gas_used.saturating_sub(tx_state_gas);
            block_regular_gas_used = block_regular_gas_used.saturating_add(tx_regular_gas);
            block_state_gas_used = block_state_gas_used.saturating_add(tx_state_gas);
        }
        let block_gas_used = block_regular_gas_used.max(block_state_gas_used);
        // EIP-7778: block-level overflow check using pre-refund gas.
        if block_gas_used > header.gas_limit {
            return Err(EvmError::Transaction(format!(
                "Gas allowance exceeded: Block gas used overflow: \
                 block_gas_used {block_gas_used} > block_gas_limit {}",
                header.gas_limit
            )));
        }

        // 4. Surface the BAL errors held back until the gas-limit check has passed:
        //    system-call coverage, then the earliest deferred per-tx error.
        Self::validate_bal_covers(
            &system_seed,
            pre_block_bal,
            &arc_bal,
            &arc_idx,
            "system calls",
            PRE_BLOCK_BAL_INDEX,
        )?;

        if let Some(err) = earliest_bal_error.take() {
            return Err(err);
        }

        // 5. Apply per-tx reads_satisfied / tracked to the shared sets (cheap
        //    hash-set ops; preserves prior semantics). Note: this does NOT
        //    blanket-clear a destroyed account's entries — only slots it
        //    genuinely read (already folded into reads_satisfied above,
        //    including destroyed-account reads via shadow_reads) are
        //    removed. A phantom storage_reads entry declared on a destroyed
        //    account (never actually read) stays in unread_storage_reads and
        //    is rejected by the leftover-reads check below.
        for (_, _, _, tracked_accounts, reads_satisfied, _) in &exec_results {
            if !unread_storage_reads.is_empty() {
                for pair in reads_satisfied {
                    unread_storage_reads.remove(pair);
                }
            }
            // The coinbase is always accessed during fee finalization (geth's
            // readerTracker records it), even when the miner fee is zero and
            // ethrex skips the load_account call.
            if !unaccessed_pure_accounts.is_empty() {
                unaccessed_pure_accounts.remove(&header.coinbase);
                for addr in tracked_accounts {
                    unaccessed_pure_accounts.remove(addr);
                }
            }
        }

        // 6. Build receipts in tx order.
        let mut receipts = Vec::with_capacity(n_txs);
        let mut cumulative_gas_used = 0_u64;
        for (_, tx_type, report, _, _, _) in exec_results {
            cumulative_gas_used += report.gas_spent;
            let mut receipt = Receipt::new(
                tx_type,
                matches!(report.result, TxResult::Success),
                cumulative_gas_used,
                report.logs,
            );
            if tx_type == TxType::Frame {
                receipt.payer = report.payer_address;
                receipt.frame_receipts = frame_receipts_from(report.frame_results);
            }
            receipts.push(receipt);
        }

        Ok((
            receipts,
            block_gas_used,
            unread_storage_reads,
            unaccessed_pure_accounts,
            tx_gas_breakdowns,
        ))
    }

    /// Gets the seeded balance for an account at `seed_idx` from BAL, falling
    /// back to system_seed/store if no BAL entry exists before that index.
    #[cfg(feature = "rayon")]
    fn seeded_balance(
        seed_idx: u32,
        acct: &ethrex_common::types::block_access_list::AccountChanges,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
    ) -> Result<U256, BalValidationError> {
        let pos = acct
            .balance_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        if pos > 0 {
            Ok(acct.balance_changes[pos - 1].post_balance)
        } else if let Some(a) = system_seed.get(&acct.address) {
            Ok(a.info.balance)
        } else {
            store
                .get_account_state(acct.address)
                .map(|a| a.balance)
                .map_err(|e| {
                    BalValidationError::Database(format!(
                        "DB error reading balance for {:?}: {e}",
                        acct.address
                    ))
                })
        }
    }

    /// Gets the seeded code hash for an account at `seed_idx` from BAL, falling
    /// back to system_seed/store if no BAL entry exists before that index.
    #[cfg(feature = "rayon")]
    fn seeded_code_hash(
        seed_idx: u32,
        acct: &ethrex_common::types::block_access_list::AccountChanges,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
    ) -> Result<H256, BalValidationError> {
        let pos = acct
            .code_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        if pos > 0 {
            let seeded_code = &acct.code_changes[pos - 1].new_code;
            Ok(if seeded_code.is_empty() {
                *EMPTY_KECCAK_HASH
            } else {
                ethrex_common::utils::keccak(seeded_code)
            })
        } else if let Some(a) = system_seed.get(&acct.address) {
            Ok(a.info.code_hash)
        } else {
            store
                .get_account_state(acct.address)
                .map(|a| a.code_hash)
                .map_err(|e| {
                    BalValidationError::Database(format!(
                        "DB error reading account state for {:?}: {e}",
                        acct.address
                    ))
                })
        }
    }

    /// Gets the seeded nonce for an account at `seed_idx` from BAL, falling
    /// back to system_seed/store if no BAL entry exists before that index.
    #[cfg(feature = "rayon")]
    fn seeded_nonce(
        seed_idx: u32,
        acct: &ethrex_common::types::block_access_list::AccountChanges,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
    ) -> Result<u64, BalValidationError> {
        let pos = acct
            .nonce_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        if pos > 0 {
            Ok(acct.nonce_changes[pos - 1].post_nonce)
        } else if let Some(a) = system_seed.get(&acct.address) {
            Ok(a.info.nonce)
        } else {
            store
                .get_account_state(acct.address)
                .map(|a| a.nonce)
                .map_err(|e| {
                    BalValidationError::Database(format!(
                        "DB error reading nonce for {:?}: {e}",
                        acct.address
                    ))
                })
        }
    }

    /// Start-of-tx `(balance, nonce, code_hash)` for `acct`: each field resolves
    /// from its own BAL change history at or before `seed_idx`, then the
    /// pre-system-call snapshot, then a single shared store read for whatever
    /// remains. Semantically identical to calling `seeded_balance` +
    /// `seeded_nonce` + `seeded_code_hash`, but reads the store at most once — the
    /// PART A no-op checks need all three for the same account, and an account
    /// with no BAL history before this tx would otherwise read it three times.
    #[cfg(feature = "rayon")]
    fn seeded_account_triple(
        seed_idx: u32,
        acct: &ethrex_common::types::block_access_list::AccountChanges,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
    ) -> Result<(U256, u64, H256), BalValidationError> {
        let bpos = acct
            .balance_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        let npos = acct
            .nonce_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        let cpos = acct
            .code_changes
            .partition_point(|c| c.block_access_index <= seed_idx);

        let mut balance = (bpos > 0).then(|| acct.balance_changes[bpos - 1].post_balance);
        let mut nonce = (npos > 0).then(|| acct.nonce_changes[npos - 1].post_nonce);
        let mut code_hash = (cpos > 0).then(|| {
            let c = &acct.code_changes[cpos - 1].new_code;
            if c.is_empty() {
                *EMPTY_KECCAK_HASH
            } else {
                ethrex_common::utils::keccak(c)
            }
        });

        // Fields with no BAL history fall back to the pre-system-call snapshot.
        if let Some(a) = system_seed.get(&acct.address) {
            balance.get_or_insert(a.info.balance);
            nonce.get_or_insert(a.info.nonce);
            code_hash.get_or_insert(a.info.code_hash);
        }

        // Anything still unresolved comes from the store (read once).
        if balance.is_none() || nonce.is_none() || code_hash.is_none() {
            let s = store.get_account_state(acct.address).map_err(|e| {
                BalValidationError::Database(format!(
                    "DB error reading account state for {:?}: {e}",
                    acct.address
                ))
            })?;
            balance.get_or_insert(s.balance);
            nonce.get_or_insert(s.nonce);
            code_hash.get_or_insert(s.code_hash);
        }

        Ok((
            balance.unwrap_or_default(),
            nonce.unwrap_or_default(),
            code_hash.unwrap_or(*EMPTY_KECCAK_HASH),
        ))
    }

    /// Start-of-tx value for a slot with no BAL `slot_changes` history to consult:
    /// the recorder's `tx_initial` fast-path (a slot the EVM genuinely wrote this
    /// tx), else the pre-tx state (system_seed, then store). Used by the
    /// execution->BAL check for a slot absent from `storage_changes`.
    #[cfg(feature = "rayon")]
    fn seeded_storage_pre_value(
        addr: Address,
        key: H256,
        slot: U256,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
        tx_initial: &SeededHashMap<(Address, U256), U256>,
    ) -> Result<U256, BalValidationError> {
        if let Some(v) = tx_initial.get(&(addr, slot)) {
            return Ok(*v);
        }
        Self::storage_from_seed_or_store(addr, key, slot, system_seed, store)
    }

    /// Pre-tx value for a slot from the in-memory snapshot, falling back to the
    /// store. Shared tail of the two `seeded_storage*` helpers.
    #[cfg(feature = "rayon")]
    fn storage_from_seed_or_store(
        addr: Address,
        key: H256,
        slot: U256,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
    ) -> Result<U256, BalValidationError> {
        if let Some(v) = system_seed
            .get(&addr)
            .and_then(|a| a.storage.get(&key))
            .copied()
        {
            Ok(v)
        } else {
            store.get_storage_value(addr, key).map_err(|e| {
                BalValidationError::Database(format!(
                    "DB error reading storage for {addr:?} slot {slot}: {e}"
                ))
            })
        }
    }

    /// Gets the seeded value for a storage slot at `seed_idx` from BAL, falling
    /// back to system_seed/store if no BAL entry exists before that index.
    ///
    /// Fast path: for a slot the EVM genuinely wrote this tx, `tx_initial` already
    /// holds the start-of-tx value it captured during execution — identical to what
    /// this function would otherwise recompute — so return it and skip the lookup.
    #[cfg(feature = "rayon")]
    fn seeded_storage(
        seed_idx: u32,
        sc: &ethrex_common::types::block_access_list::SlotChange,
        addr: Address,
        key: H256,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
        tx_initial: &SeededHashMap<(Address, U256), U256>,
    ) -> Result<U256, BalValidationError> {
        if let Some(v) = tx_initial.get(&(addr, sc.slot)) {
            return Ok(*v);
        }
        let pos = sc
            .slot_changes
            .partition_point(|c| c.block_access_index <= seed_idx);
        if pos > 0 {
            Ok(sc.slot_changes[pos - 1].post_value)
        } else {
            Self::storage_from_seed_or_store(addr, key, sc.slot, system_seed, store)
        }
    }

    /// Validates that a tx's post-execution state matches BAL claims.
    ///
    /// Replaces the previous snapshot->diff->validate approach:
    /// - No HashMap clone needed (reconstructs seeded values from BAL)
    /// - Uses pre-built index for O(1) account lookups
    /// - Uses binary search on sorted change lists
    ///
    /// `bal_idx`: block_access_index for this tx (tx_idx + 1)
    /// `seed_idx`: max BAL index used for seeding (= tx_idx = bal_idx - 1)
    /// `current_state`: post-execution account state from per-tx DB
    /// `codes`: code cache from per-tx DB (for code change validation)
    /// `bal`: the block access list
    /// `index`: pre-built validation index
    /// `system_seed`: pre-system-call state snapshot (for extraneous entry detection)
    /// `store`: database (fallback for pre-state lookups)
    /// `pure_reads`: slots the shadow recorder observed as pure reads (never
    ///   written); the execution->BAL check skips the seeded pre-state lookup for these since a
    ///   genuine read cannot diverge from its pre-tx value. Pass an empty set to
    ///   validate every slot unconditionally (e.g. from unit tests).
    /// `tx_initial`: start-of-tx storage values the EVM already captured for
    ///   written slots (`(addr, slot) -> pre_value`); used as the storage seed
    ///   fast-path so `seeded_storage` avoids a store read. Pass an empty map to
    ///   force the store fallback (e.g. from unit tests).
    ///
    /// Exposed as `pub` (rather than crate-private) solely so the direct
    /// `validate_tx_execution` unit tests in the `ethrex-test` crate
    /// (`test/tests/blockchain/bal_validate_tx_execution_tests.rs`) can call it.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn validate_tx_execution(
        bal_idx: u32,
        seed_idx: u32,
        current_state: &CacheDB,
        codes: &SeededHashMap<H256, Code>,
        bal: &BlockAccessList,
        index: &BalAddressIndex,
        system_seed: &CacheDB,
        store: &Arc<dyn Database>,
        pure_reads: &SeededHashSet<(Address, U256)>,
        tx_initial: &SeededHashMap<(Address, U256), U256>,
    ) -> Result<(), BalValidationError> {
        // BAL -> execution: for each BAL account with changes at bal_idx,
        // verify execution produced the matching post-state (and that no
        // claimed change is a no-op equal to the start-of-tx value).
        if let Some(active_accounts) = index.tx_to_accounts.get(&bal_idx) {
            for &acct_inner_idx in active_accounts {
                let acct = &bal.accounts()[acct_inner_idx];
                let addr = acct.address;
                let actual = current_state.get(&addr);
                // Start-of-tx (balance, nonce, code_hash), computed once per account
                // and shared by the balance/nonce/code no-op checks below so an
                // account with no BAL history isn't read from the store three times.
                let mut seeded_info: Option<(U256, u64, H256)> = None;

                // Balance
                if let Some(expected) = find_exact_change_balance(&acct.balance_changes, bal_idx) {
                    match actual {
                        Some(a) if a.info.balance == expected => {
                            // No-op check: a BAL balance change is only canonical if
                            // it actually differs from the start-of-tx seeded balance
                            // (the builder MUST NOT record round-tripped balances).
                            if seeded_info.is_none() {
                                seeded_info = Some(Self::seeded_account_triple(
                                    seed_idx,
                                    acct,
                                    system_seed,
                                    store,
                                )?);
                            }
                            let seeded = seeded_info.unwrap_or_default().0;
                            if expected == seeded {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL balance change \
                                     at index {bal_idx}: post==pre=={expected}"
                                )));
                            }
                        }
                        Some(a) => {
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} balance mismatch at index {bal_idx}: BAL={expected}, exec={} (diff={})",
                                a.info.balance,
                                describe_balance_diff(expected, a.info.balance),
                            )));
                        }
                        None => {
                            // Account absent from execution state, yet the BAL declares a
                            // balance change for it at this tx. Never canonical: either it
                            // differs from the start-of-tx seeded balance (a real mismatch)
                            // or equals it (a spurious no-op the builder must not record).
                            // Reject both to match the sequential path; the state root does
                            // NOT catch the no-op case (post==pre leaves the root unchanged).
                            let seeded = Self::seeded_balance(seed_idx, acct, system_seed, store)?;
                            if expected == seeded {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL balance change \
                                     at index {bal_idx} for an account absent from execution \
                                     state: post==pre=={expected}"
                                )));
                            }
                            // Describe the entry by its counts, never its contents, so the
                            // message's size does not depend on the entry.
                            let slot_changes: usize = acct
                                .storage_changes
                                .iter()
                                .map(|sc| sc.slot_changes.len())
                                .sum();
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} has BAL balance change at {bal_idx} \
                                 but not in execution state (expected={expected}, pre={seeded}; \
                                 the entry has {} balance, {} nonce and {} code changes, and \
                                 {slot_changes} changes over {} storage slots)",
                                acct.balance_changes.len(),
                                acct.nonce_changes.len(),
                                acct.code_changes.len(),
                                acct.storage_changes.len(),
                            )));
                        }
                    }
                }

                // Nonce
                if let Some(expected) = find_exact_change_nonce(&acct.nonce_changes, bal_idx) {
                    match actual {
                        Some(a) if a.info.nonce == expected => {
                            // No-op check: nonces are only ever recorded via a strict
                            // increment (or a one-time fixed-value predeploy install
                            // that also strictly increases), so a canonical BAL nonce
                            // change can never equal the start-of-tx seeded nonce.
                            if seeded_info.is_none() {
                                seeded_info = Some(Self::seeded_account_triple(
                                    seed_idx,
                                    acct,
                                    system_seed,
                                    store,
                                )?);
                            }
                            let seeded = seeded_info.unwrap_or_default().1;
                            if expected == seeded {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL nonce change \
                                     at index {bal_idx}: post==pre=={expected}"
                                )));
                            }
                        }
                        Some(a) => {
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} nonce mismatch at index {bal_idx}: BAL={expected}, exec={}",
                                a.info.nonce
                            )));
                        }
                        None => {
                            // Account absent from execution state, yet the BAL declares a
                            // nonce change: reject the no-op (post==pre) and the mismatch
                            // alike (see the balance arm rationale).
                            let seeded = Self::seeded_nonce(seed_idx, acct, system_seed, store)?;
                            if expected == seeded {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL nonce change \
                                     at index {bal_idx} for an account absent from execution \
                                     state: post==pre=={expected}"
                                )));
                            }
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} has BAL nonce change at {bal_idx} \
                                 but not in execution state (expected={expected}, pre={seeded})"
                            )));
                        }
                    }
                }

                // Code
                if let Some(expected_code) = find_exact_change_code(&acct.code_changes, bal_idx) {
                    match actual {
                        Some(a) => {
                            let actual_code = if let Some(c) = codes.get(&a.info.code_hash) {
                                c.code_bytes()
                            } else {
                                let c = store.get_account_code(a.info.code_hash).map_err(|e| {
                                    BalValidationError::Database(format!(
                                        "DB error reading account code for {addr:?}: {e}"
                                    ))
                                })?;
                                c.code_bytes()
                            };
                            if actual_code != *expected_code {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} code mismatch at index {bal_idx}"
                                )));
                            }
                            // No-op check: a BAL code change is only canonical if
                            // it actually differs from the start-of-tx seeded code.
                            if seeded_info.is_none() {
                                seeded_info = Some(Self::seeded_account_triple(
                                    seed_idx,
                                    acct,
                                    system_seed,
                                    store,
                                )?);
                            }
                            let seeded_hash = seeded_info.unwrap_or_default().2;
                            if a.info.code_hash == seeded_hash {
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL code change \
                                     at index {bal_idx}"
                                )));
                            }
                        }
                        None => {
                            // No-op check: compare against pre-state code.
                            // Try system_seed + codes cache first, then fall
                            // back to store (consistent with balance/nonce).
                            let code_hash = if let Some(a) = system_seed.get(&addr) {
                                a.info.code_hash
                            } else {
                                store
                                    .get_account_state(addr)
                                    .map(|a| a.code_hash)
                                    .map_err(|e| {
                                        BalValidationError::Database(format!(
                                            "DB error reading account state for {addr:?}: {e}"
                                        ))
                                    })?
                            };
                            let pre_code = if let Some(c) = codes.get(&code_hash) {
                                c.code_bytes()
                            } else {
                                let c = store.get_account_code(code_hash).map_err(|e| {
                                    BalValidationError::Database(format!(
                                        "DB error reading account code for hash \
                                             {code_hash:?}: {e}"
                                    ))
                                })?;
                                c.code_bytes()
                            };
                            if *expected_code == pre_code {
                                // Spurious no-op: BAL code change equals pre-state code
                                // for an account absent from execution state. Reject to
                                // match the sequential path (the state root won't catch it).
                                return Err(BalValidationError::Mismatch(format!(
                                    "account {addr:?} has spurious no-op BAL code change \
                                     at index {bal_idx} for an account absent from execution state"
                                )));
                            }
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} has BAL code change at {bal_idx} \
                                 but not in execution state"
                            )));
                        }
                    }
                }

                // Storage
                for sc in &acct.storage_changes {
                    if let Some(expected_value) =
                        find_exact_change_storage(&sc.slot_changes, bal_idx)
                    {
                        let key = ethrex_common::utils::u256_to_h256(sc.slot);
                        let actual_value = actual.and_then(|a| a.storage.get(&key)).copied();
                        if actual_value != Some(expected_value) {
                            // Slot absent from execution state. Compare against the
                            // start-of-tx seeded value: an entry equal to it is a
                            // spurious no-op (post==pre) that the builder must not
                            // record. Reject it to match the sequential path — the
                            // state root won't catch it since the value is unchanged.
                            if actual.is_none() || actual_value.is_none() {
                                let seeded = Self::seeded_storage(
                                    seed_idx,
                                    sc,
                                    addr,
                                    key,
                                    system_seed,
                                    store,
                                    tx_initial,
                                )?;
                                if expected_value == seeded {
                                    return Err(BalValidationError::Mismatch(format!(
                                        "account {addr:?} has spurious no-op BAL storage \
                                         change for slot {} at index {bal_idx} for a slot \
                                         absent from execution state: post==pre=={expected_value}",
                                        sc.slot
                                    )));
                                }
                            }
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} storage slot {} mismatch at index {bal_idx}: \
                                 BAL={expected_value}, exec={actual_value:?}",
                                sc.slot
                            )));
                        }
                        // Matching arm: slot present in execution state and equal
                        // to expected. Reject spurious no-op entries (post == the
                        // start-of-tx seeded value).
                        let seeded = Self::seeded_storage(
                            seed_idx,
                            sc,
                            addr,
                            key,
                            system_seed,
                            store,
                            tx_initial,
                        )?;
                        if expected_value == seeded {
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} has spurious no-op BAL storage change for \
                                 slot {} at index {bal_idx}",
                                sc.slot
                            )));
                        }
                    }
                }
            }
        }

        // execution -> BAL: for each account modified by execution, verify every
        // mutation it produced is claimed by the BAL (no unrecorded change). The state is
        // seeded, so a rejection names the lowest offending account and slot.
        first_failure_by_key(current_state, |addr, account| {
            if account.is_unmodified() {
                return Ok(());
            }

            let Some(&bal_acct_idx) = index.addr_to_idx.get(addr) else {
                // Account is Modified but absent from BAL. Could be a warm-access
                // artifact (get_account_mut without value changes) or a genuine
                // missing entry. Compare with pre-execution state to distinguish.
                let pre = system_seed
                    .get(addr)
                    .map(|a| (a.info.balance, a.info.nonce, a.info.code_hash))
                    .or_else(|| {
                        store
                            .get_account_state(*addr)
                            .ok()
                            .map(|a| (a.balance, a.nonce, a.code_hash))
                    })
                    .unwrap_or_default();
                let post = (
                    account.info.balance,
                    account.info.nonce,
                    account.info.code_hash,
                );
                if pre != post {
                    return Err(BalValidationError::Mismatch(format!(
                        "account {addr:?} was modified by execution but is absent from BAL"
                    )));
                }
                return Ok(());
            };

            let acct = &bal.accounts()[bal_acct_idx];

            // Balance: if BAL has no change at bal_idx, execution must not have changed it
            if !has_exact_change_balance(&acct.balance_changes, bal_idx) {
                let seeded = Self::seeded_balance(seed_idx, acct, system_seed, store)?;
                if account.info.balance != seeded {
                    return Err(BalValidationError::Mismatch(format!(
                        "account {addr:?} balance changed by execution ({}) but BAL has no \
                         balance change at index {bal_idx} (seeded={seeded})",
                        account.info.balance
                    )));
                }
            }

            // Nonce: same pattern
            if !has_exact_change_nonce(&acct.nonce_changes, bal_idx) {
                let seeded = Self::seeded_nonce(seed_idx, acct, system_seed, store)?;
                if account.info.nonce != seeded {
                    return Err(BalValidationError::Mismatch(format!(
                        "account {addr:?} nonce changed by execution ({}) but BAL has no \
                         nonce change at index {bal_idx} (seeded={seeded})",
                        account.info.nonce
                    )));
                }
            }

            // Code: same pattern — use keccak256 of the raw bytes directly to
            // avoid reconstructing a full Code object (seed_db_from_bal already
            // did that work; here we only need the hash for comparison).
            if !has_exact_change_code(&acct.code_changes, bal_idx) {
                let seeded_hash = Self::seeded_code_hash(seed_idx, acct, system_seed, store)?;
                if account.info.code_hash != seeded_hash {
                    return Err(BalValidationError::Mismatch(format!(
                        "account {addr:?} code changed by execution but BAL has no \
                         code change at index {bal_idx} (seeded_hash={seeded_hash:?})"
                    )));
                }
            }

            // Storage: for each slot in execution state, check it's expected
            first_failure_by_key(&account.storage, |key_h256, &value| {
                let slot_u256 = u256_from_big_endian_const(key_h256.0);
                // EIP-7928 requires storage_changes sorted by slot, so use binary search.
                let pos = acct
                    .storage_changes
                    .partition_point(|sc| sc.slot < slot_u256);
                if pos < acct.storage_changes.len() && acct.storage_changes[pos].slot == slot_u256 {
                    let sc = &acct.storage_changes[pos];
                    if !has_exact_change_storage(&sc.slot_changes, bal_idx) {
                        // Compare against the start-of-tx value. `seeded_storage` falls
                        // back to system_seed -> store when the slot has no BAL change
                        // at or before this tx (seeded_pos == 0), so a write at this tx
                        // whose BAL entry was omitted is still caught rather than skipped.
                        let seeded = Self::seeded_storage(
                            seed_idx,
                            sc,
                            *addr,
                            *key_h256,
                            system_seed,
                            store,
                            tx_initial,
                        )?;
                        if value != seeded {
                            return Err(BalValidationError::Mismatch(format!(
                                "account {addr:?} storage slot {slot_u256} changed by \
                                 execution ({value}) but BAL has no change at index \
                                 {bal_idx} (seeded={seeded})"
                            )));
                        }
                    }
                }
                // Slot not in BAL storage_changes (a slot is in at most one of
                // storage_changes/storage_reads per EIP-7928 ordering rules). A value
                // that diverges from the start-of-tx baseline means execution WROTE the
                // slot but the write was not recorded in storage_changes — non-canonical.
                // A genuine read leaves value == pre_value and passes. This catches both
                // an entirely-absent slot AND a real write mis-declared under
                // storage_reads: the shadow-reads check in execute_block_parallel only
                // verifies the slot is present in *some* list, never that a changed value
                // was recorded in the correct one.
                //
                // Fast path: the recorder proved this slot a pure read (writes are
                // excluded from `pure_reads`), so its value equals the pre-tx value by
                // construction — skip the DB-backed seeded lookup entirely.
                else if !pure_reads.contains(&(*addr, slot_u256)) {
                    // This slot has no `storage_changes` entry, so there is no BAL
                    // slot history to seed from; take the start-of-tx value straight
                    // from the recorder fast-path / pre-tx state. A written slot hits
                    // `tx_initial` and skips the store read.
                    let pre_value = Self::seeded_storage_pre_value(
                        *addr,
                        *key_h256,
                        slot_u256,
                        system_seed,
                        store,
                        tx_initial,
                    )?;
                    if value != pre_value {
                        let declared_as_read = acct.storage_reads.contains(&slot_u256);
                        return Err(BalValidationError::Mismatch(format!(
                            "account {addr:?} storage slot {slot_u256} was written by \
                             execution ({value}) but has no storage_changes entry at index \
                             {bal_idx} (pre_value={pre_value}, declared_as_read={declared_as_read})"
                        )));
                    }
                }
                Ok(())
            })
        })
    }

    /// Validates BAL entries at the withdrawal index against actual post-withdrawal state.
    ///
    /// After `process_withdrawals` + `extract_all_requests_levm` run on the BAL-seeded
    /// DB, `current_accounts_state` reflects the actual state. Validation is bidirectional:
    ///
    /// BAL -> DB: every BAL claim at the withdrawal index must match the DB.
    /// DB -> BAL: every account modified during the withdrawal/request phase
    ///         must have a corresponding BAL entry. Without this reverse check, a
    ///         malicious builder could omit a withdrawal recipient from the BAL,
    ///         causing the BAL-derived state root to exclude the withdrawal balance
    ///         change.
    #[cfg(feature = "rayon")]
    fn validate_bal_withdrawal_index(
        db: &GeneralizedDatabase,
        bal: &BlockAccessList,
        withdrawal_idx: u32,
        index: &BalAddressIndex,
    ) -> Result<(), EvmError> {
        // BAL -> DB: For each BAL account with changes at the withdrawal index,
        //         verify the DB matches.
        for acct in bal.accounts() {
            let addr = acct.address;
            let actual = db.current_accounts_state.get(&addr);

            // Balance
            if let Some(expected) = find_exact_change_balance(&acct.balance_changes, withdrawal_idx)
            {
                match actual {
                    Some(a) if a.info.balance == expected => {}
                    Some(a) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} balance \
                             mismatch at index {withdrawal_idx}: BAL={expected}, actual={}",
                            a.info.balance
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} has \
                             balance change at index {withdrawal_idx} but was not touched \
                             by withdrawal/request phase"
                        )));
                    }
                }
            }

            // Nonce
            if let Some(expected) = find_exact_change_nonce(&acct.nonce_changes, withdrawal_idx) {
                match actual {
                    Some(a) if a.info.nonce == expected => {}
                    Some(a) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} nonce \
                             mismatch at index {withdrawal_idx}: BAL={expected}, actual={}",
                            a.info.nonce
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} has \
                             nonce change at index {withdrawal_idx} but was not touched \
                             by withdrawal/request phase"
                        )));
                    }
                }
            }

            // Code
            if let Some(expected_code) = find_exact_change_code(&acct.code_changes, withdrawal_idx)
            {
                let code_hash = if expected_code.is_empty() {
                    *EMPTY_KECCAK_HASH
                } else {
                    ethrex_common::utils::keccak(expected_code)
                };
                match actual {
                    Some(a) if a.info.code_hash == code_hash => {}
                    Some(_) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} code \
                             mismatch at index {withdrawal_idx}"
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} has \
                             code change at index {withdrawal_idx} but was not touched \
                             by withdrawal/request phase"
                        )));
                    }
                }
            }

            // Storage writes
            for sc in &acct.storage_changes {
                if let Some(expected_value) =
                    find_exact_change_storage(&sc.slot_changes, withdrawal_idx)
                {
                    let key = ethrex_common::utils::u256_to_h256(sc.slot);
                    let actual_value = actual.and_then(|a| a.storage.get(&key)).copied();
                    if actual_value != Some(expected_value) {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} storage \
                             slot {} mismatch at index {withdrawal_idx}: BAL={expected_value}, \
                             actual={actual_value:?}",
                            sc.slot
                        )));
                    }
                }
            }
        }

        // DB -> BAL: For each account modified during the withdrawal/request phase,
        //         verify it has a corresponding BAL entry claiming the change. The state
        //         is seeded, so a rejection names the lowest offending account and slot.
        first_failure_by_key(&db.current_accounts_state, |addr, account| {
            if account.is_unmodified() {
                return Ok(());
            }

            let Some(&bal_acct_idx) = index.addr_to_idx.get(addr) else {
                // Account modified during withdrawal/request phase but absent
                // from BAL entirely. Compare with pre-state (store) to
                // distinguish genuine mutations from warm-access artifacts.
                let pre_state = db.store.get_account_state(*addr).map_err(|e| {
                    EvmError::Custom(format!(
                        "BAL validation failed for withdrawal: db error reading \
                         account {addr:?}: {e}"
                    ))
                })?;
                let pre = (pre_state.balance, pre_state.nonce, pre_state.code_hash);
                let post = (
                    account.info.balance,
                    account.info.nonce,
                    account.info.code_hash,
                );
                if pre != post {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for withdrawal: account {addr:?} was modified \
                         during withdrawal/request phase but is absent from BAL"
                    )));
                }
                // Also check storage: if any slot differs from pre-state,
                // the account should have been in the BAL.
                return first_failure_by_key(&account.storage, |key_h256, &value| {
                    let pre_value = db.store.get_storage_value(*addr, *key_h256).map_err(|e| {
                        EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: db error reading \
                                 storage {addr:?}[{}]: {e}",
                            u256_from_big_endian_const(key_h256.0)
                        ))
                    })?;
                    if value != pre_value {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} storage \
                             slot {} changed during withdrawal/request phase but is absent \
                             from BAL",
                            u256_from_big_endian_const(key_h256.0)
                        )));
                    }
                    Ok(())
                });
            };

            let acct = &bal.accounts()[bal_acct_idx];

            // Balance: if BAL has no change at withdrawal_idx, the withdrawal
            // phase must not have changed it relative to the last BAL entry.
            if !has_exact_change_balance(&acct.balance_changes, withdrawal_idx) {
                let seeded = match acct.balance_changes.last() {
                    Some(c) => c.post_balance,
                    None => {
                        db.store
                            .get_account_state(*addr)
                            .map_err(|e| {
                                EvmError::Custom(format!(
                                    "BAL validation failed for withdrawal: db error reading \
                                 account {addr:?}: {e}"
                                ))
                            })?
                            .balance
                    }
                };
                if account.info.balance != seeded {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for withdrawal: account {addr:?} balance \
                         changed during withdrawal/request phase ({}) but BAL has no \
                         balance change at index {withdrawal_idx} (last_bal={seeded})",
                        account.info.balance
                    )));
                }
            }

            // Nonce
            if !has_exact_change_nonce(&acct.nonce_changes, withdrawal_idx) {
                let seeded = match acct.nonce_changes.last() {
                    Some(c) => c.post_nonce,
                    None => {
                        db.store
                            .get_account_state(*addr)
                            .map_err(|e| {
                                EvmError::Custom(format!(
                                    "BAL validation failed for withdrawal: db error reading \
                                 account {addr:?}: {e}"
                                ))
                            })?
                            .nonce
                    }
                };
                if account.info.nonce != seeded {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for withdrawal: account {addr:?} nonce \
                         changed during withdrawal/request phase ({}) but BAL has no \
                         nonce change at index {withdrawal_idx} (last_bal={seeded})",
                        account.info.nonce
                    )));
                }
            }

            // Code
            if !has_exact_change_code(&acct.code_changes, withdrawal_idx) {
                let seeded_hash = match acct.code_changes.last() {
                    Some(c) if c.new_code.is_empty() => *EMPTY_KECCAK_HASH,
                    Some(c) => ethrex_common::utils::keccak(&c.new_code),
                    None => {
                        db.store
                            .get_account_state(*addr)
                            .map_err(|e| {
                                EvmError::Custom(format!(
                                    "BAL validation failed for withdrawal: db error reading \
                                 account {addr:?}: {e}"
                                ))
                            })?
                            .code_hash
                    }
                };
                if account.info.code_hash != seeded_hash {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for withdrawal: account {addr:?} code \
                         changed during withdrawal/request phase but BAL has no \
                         code change at index {withdrawal_idx} \
                         (actual={:?}, last_bal={seeded_hash:?})",
                        account.info.code_hash
                    )));
                }
            }

            // Storage: for each slot in the withdrawal/request-phase state,
            // verify the BAL has a corresponding entry or the value is unchanged.
            first_failure_by_key(&account.storage, |key_h256, &value| {
                let slot_u256 = u256_from_big_endian_const(key_h256.0);
                let pos = acct
                    .storage_changes
                    .partition_point(|sc| sc.slot < slot_u256);
                if pos < acct.storage_changes.len() && acct.storage_changes[pos].slot == slot_u256 {
                    let sc = &acct.storage_changes[pos];
                    if !has_exact_change_storage(&sc.slot_changes, withdrawal_idx) {
                        // No BAL entry at withdrawal_idx; compare against
                        // last BAL entry (the seeded value).
                        let seeded = match sc.slot_changes.last() {
                            Some(c) => c.post_value,
                            None => db.store.get_storage_value(*addr, *key_h256).map_err(|e| {
                                EvmError::Custom(format!(
                                    "BAL validation failed for withdrawal: db error reading \
                                     storage {addr:?}[{slot_u256}]: {e}"
                                ))
                            })?,
                        };
                        if value != seeded {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed for withdrawal: account {addr:?} \
                                 storage slot {slot_u256} changed during withdrawal/request \
                                 phase ({value}) but BAL has no change at index \
                                 {withdrawal_idx} (last_bal={seeded})"
                            )));
                        }
                    }
                } else {
                    // Slot not in BAL storage_changes at all: verify it
                    // wasn't actually mutated during the withdrawal/request phase.
                    let pre_value = db.store.get_storage_value(*addr, *key_h256).map_err(|e| {
                        EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: db error reading \
                             storage {addr:?}[{slot_u256}]: {e}"
                        ))
                    })?;
                    if value != pre_value {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for withdrawal: account {addr:?} \
                             storage slot {slot_u256} changed during withdrawal/request \
                             phase ({value}) but slot is absent from BAL storage_changes \
                             (pre={pre_value})"
                        )));
                    }
                }
                Ok(())
            })
        })
    }

    /// Validates supplied-BAL entries at the pre-execution index (0) on the
    /// parallel import path. `validate_tx_execution` covers indices `1..=n` and
    /// `validate_bal_withdrawal_index` covers `n+1`, but index 0 — the pre-block
    /// system calls (EIP-2935 block-hash history, EIP-4788 beacon root) — had no
    /// validator. A spurious no-op entry at index 0 (`post == pre-block value`,
    /// e.g. a `balance: 0` change for an untouched empty account) leaves the
    /// BAL-derived state root unchanged, so it slipped past both the downstream
    /// `validate_state_root` check and content validation: the parallel path
    /// accepted a block the sequential/full-rebuild path rejects.
    ///
    /// Must run right after `prepare_block`, while `current_accounts_state` still
    /// holds the pre-exec changes (`get_state_transitions_tx` drains it). The
    /// check is BAL -> DB only: an index-0 entry for an account the pre-exec
    /// phase never touched, whose value diverges from the post-`prepare_block`
    /// state, or whose value equals the pre-block value (a no-op), is rejected.
    /// Omissions and genuine divergences change the state root and are already
    /// caught by `validate_state_root`; the no-op case is the one this closes.
    #[cfg(feature = "rayon")]
    fn validate_bal_pre_exec_index(
        db: &GeneralizedDatabase,
        bal: &BlockAccessList,
        index: &BalAddressIndex,
    ) -> Result<(), EvmError> {
        let Some(active_accounts) = index.tx_to_accounts.get(&PRE_BLOCK_BAL_INDEX) else {
            return Ok(());
        };

        // Pre-block seed: index-0 changes have no BAL history before them, so the
        // start-of-block value comes straight from the store, which on the import
        // path is still the unmodified parent state. Returns (balance, nonce,
        // code_hash); absent accounts default to (0, 0, EMPTY_KECCAK_HASH).
        let pre_account = |addr: Address| -> Result<(U256, u64, H256), EvmError> {
            let s = db.store.get_account_state(addr).map_err(|e| {
                EvmError::Custom(format!(
                    // "system_tx" names the pre-execution system-call phase, block
                    // access index 0. The label is part of the wire contract, not just
                    // prose: the EEST exception mappers resolve
                    // BlockException.INVALID_BLOCK_ACCESS_LIST by matching
                    // "BAL validation failed for (tx N|system_tx|withdrawal)", so a
                    // phase name outside that set leaves a correct rejection classified
                    // as some other exception and the conformance test fails.
                    "BAL validation failed for system_tx: db error reading account {addr:?}: {e}"
                ))
            })?;
            Ok((s.balance, s.nonce, s.code_hash))
        };

        for &acct_inner_idx in active_accounts {
            let acct = &bal.accounts()[acct_inner_idx];
            let addr = acct.address;
            let actual = db.current_accounts_state.get(&addr);

            // Balance
            if let Some(expected) =
                find_exact_change_balance(&acct.balance_changes, PRE_BLOCK_BAL_INDEX)
            {
                match actual {
                    Some(a) if a.info.balance == expected => {
                        if expected == pre_account(addr)?.0 {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed for system_tx: account {addr:?} has spurious \
                                 no-op balance change at index 0: post==pre=={expected}"
                            )));
                        }
                    }
                    Some(a) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} balance mismatch \
                             at index 0: BAL={expected}, actual={}",
                            a.info.balance
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} has balance \
                             change at index 0 but was not touched by the pre-exec phase"
                        )));
                    }
                }
            }

            // Nonce
            if let Some(expected) =
                find_exact_change_nonce(&acct.nonce_changes, PRE_BLOCK_BAL_INDEX)
            {
                match actual {
                    Some(a) if a.info.nonce == expected => {
                        if expected == pre_account(addr)?.1 {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed for system_tx: account {addr:?} has spurious \
                                 no-op nonce change at index 0: post==pre=={expected}"
                            )));
                        }
                    }
                    Some(a) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} nonce mismatch \
                             at index 0: BAL={expected}, actual={}",
                            a.info.nonce
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} has nonce \
                             change at index 0 but was not touched by the pre-exec phase"
                        )));
                    }
                }
            }

            // Code
            if let Some(expected_code) =
                find_exact_change_code(&acct.code_changes, PRE_BLOCK_BAL_INDEX)
            {
                let expected_hash = if expected_code.is_empty() {
                    *EMPTY_KECCAK_HASH
                } else {
                    ethrex_common::utils::keccak(expected_code)
                };
                match actual {
                    Some(a) if a.info.code_hash == expected_hash => {
                        if expected_hash == pre_account(addr)?.2 {
                            return Err(EvmError::Custom(format!(
                                "BAL validation failed for system_tx: account {addr:?} has spurious \
                                 no-op code change at index 0"
                            )));
                        }
                    }
                    Some(_) => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} code mismatch \
                             at index 0"
                        )));
                    }
                    None => {
                        return Err(EvmError::Custom(format!(
                            "BAL validation failed for system_tx: account {addr:?} has code \
                             change at index 0 but was not touched by the pre-exec phase"
                        )));
                    }
                }
            }

            // Storage
            for sc in &acct.storage_changes {
                let Some(expected_value) =
                    find_exact_change_storage(&sc.slot_changes, PRE_BLOCK_BAL_INDEX)
                else {
                    continue;
                };
                let key = ethrex_common::utils::u256_to_h256(sc.slot);
                let actual_value = actual.and_then(|a| a.storage.get(&key)).copied();
                if actual_value != Some(expected_value) {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for system_tx: account {addr:?} storage slot {} \
                         mismatch at index 0: BAL={expected_value}, actual={actual_value:?}",
                        sc.slot
                    )));
                }
                let pre_value = db.store.get_storage_value(addr, key).map_err(|e| {
                    EvmError::Custom(format!(
                        "BAL validation failed for system_tx: db error reading storage {addr:?} \
                         slot {}: {e}",
                        sc.slot
                    ))
                })?;
                if expected_value == pre_value {
                    return Err(EvmError::Custom(format!(
                        "BAL validation failed for system_tx: account {addr:?} has spurious no-op \
                         storage change for slot {} at index 0: post==pre=={expected_value}",
                        sc.slot
                    )));
                }
            }
        }

        Ok(())
    }

    /// Pre-warms state by executing all transactions in parallel, grouped by sender.
    ///
    /// The `store` parameter should be a `CachingDatabase`-wrapped store so that
    /// parallel workers can benefit from shared caching. The same cache should
    /// be used by the sequential execution phase.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_block(
        block: &Block,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        cancelled: &AtomicBool,
        writes: Option<&dyn WarmWritesSink>,
        results: Option<&WarmedTxs>,
        // Whether units may run discovery passes while the store reads from the disk.
        discovery: bool,
        // Signaled as soon as Wave-1 warming completes so concurrent merkleizers can start
        // flushing storage tries immediately while spare cores run Wave-2 conflict re-warming.
        wave1_done: Option<&AtomicBool>,
        // Optional caller-owned classifier sampler shared with sequential execution when `results`
        // is `None` (committed by the caller only after both warming and execution finish).
        external_sampler: Option<&ColdBlockSampler>,
    ) -> Result<(), EvmError> {
        Self::warm_block_with_tx_cache(
            block,
            store,
            vm_type,
            crypto,
            cancelled,
            None,
            writes,
            results,
            results.and_then(WarmedTxs::tx_cache),
            discovery,
            wave1_done,
            external_sampler,
        )
    }

    /// Variant of [`Self::warm_block`] that accepts a block-scoped [`BlockTxCache`] independently
    /// of `results` (and an optional `Arc<AtomicBool>` cancellation handle for [`WarmingStore`]
    /// read-level cancellation even when `results` is `None`, such as L2 or BAL sequential
    /// warming).
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_block_with_tx_cache(
        block: &Block,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        cancelled: &AtomicBool,
        cancel_store: Option<Arc<AtomicBool>>,
        writes: Option<&dyn WarmWritesSink>,
        results: Option<&WarmedTxs>,
        tx_cache: Option<&BlockTxCache>,
        discovery: bool,
        wave1_done: Option<&AtomicBool>,
        external_sampler: Option<&ColdBlockSampler>,
    ) -> Result<(), EvmError> {
        const HEAD_PRE_RECOVER_TXS: usize = 32;
        const HEAD_HEAVY_GAS: u64 = 1_000_000;
        let should_stop = || cancelled.load(Ordering::Relaxed);
        // Reusable replay captures are L1-only and native-crypto-only (L2 fee-vault semantics
        // must never publish a capture that L1 execution could replay).
        let results = results.filter(|r| {
            matches!(vm_type, VMType::L1)
                && crypto.is_native_crypto()
                && r.matches_block(&block.header, &block.body.transactions)
        });
        let verified_header_hash = results
            .is_some()
            .then(|| block.header.compute_block_hash(&NativeCrypto));
        let tx_cache_opt = tx_cache
            .filter(|c| c.matches_bound_slice(&block.body.transactions))
            .or_else(|| results.and_then(WarmedTxs::tx_cache))
            .or(tx_cache);
        let cold = store_reads_are_cold();
        let writes = writes.filter(|_| {
            (discovery && cold)
                || warm_store_trie_prefetch_enabled(ethrex_common::utils::effective_fast_cpus())
        });
        let block_chain_config = store.get_chain_config()?;
        let block_chain_id = block_chain_config.chain_id;
        let block_fork = block_chain_config.fork(block.header.timestamp);
        let auth_budget = AtomicUsize::new(MAX_EIP7702_PREWARM_AUTHS);
        let owned_sampler = external_sampler
            .is_none()
            .then(|| COLD_STORE.block_sampler(block.header.number));
        let sampler: &BlockReadSampler<'static> = match (external_sampler, owned_sampler.as_ref()) {
            (Some(ext), _) => &ext.0,
            (None, Some(owned)) => owned,
            (None, None) => {
                unreachable!("owned_sampler is constructed when external_sampler is None")
            }
        };
        let discovery_gas = DiscoveryGas::new(block.header.gas_limit);
        let txs = &block.body.transactions;

        // Warm-store fast path: recover the first 32 senders fine-grained (~50 µs across all
        // workers) so Core 0 hits cached senders immediately, then start warming `0..32` right
        // away while recovering senders `32..N` concurrently in parallel. Requires >= 2 Rayon
        // threads so head warming never sits queued behind a single-thread Wave-2 join.
        let warmed = if !cold
            && let Some(results) = results
            && txs.len() > HEAD_PRE_RECOVER_TXS
            && rayon::current_num_threads() >= 2
        {
            let Some(head_with_sender) = recover_tx_slice_senders_with_cache(
                txs,
                0..HEAD_PRE_RECOVER_TXS,
                tx_cache_opt,
                crypto,
                true,
                &should_stop,
            )?
            else {
                return Ok(());
            };
            let mut head_units = split_warm_monster_sender_groups(
                group_by_sender(&head_with_sender),
                block.header.gas_limit,
            );
            let mut head_first_split: FxHashMap<Address, usize> = FxHashMap::default();
            for unit in head_units.iter().filter(|unit| unit.split) {
                let first = head_first_split.entry(unit.sender).or_insert(usize::MAX);
                *first = (*first).min(unit.first_position());
            }
            for unit in head_units.iter().filter(|unit| unit.split) {
                if head_first_split.get(&unit.sender) != Some(&unit.first_position()) {
                    results.mark_needs_overlay_warm(unit.first_position());
                }
            }
            // A heavy transaction in the head is discovered up front as in the rest of the block,
            // and its unit is warmed first so the discovery starts before execution reaches it.
            let head_upfront = |unit: &WarmUnit<'_>| {
                unit_discovery_passes(
                    discovery,
                    false,
                    unit.txs.len() == 1 && !unit.split,
                    unit.gas_limit(),
                    false,
                )
            };
            head_units.sort_by_key(|u| {
                (
                    !head_upfront(u).1,
                    u.gas_limit() < HEAD_HEAVY_GAS,
                    u.first_position(),
                )
            });
            let head_senders: FxHashSet<Address> = head_units.iter().map(|u| u.sender).collect();

            results.set_parent_store(&store);
            let head_store = WarmingStore::wrap(store.clone(), Some(results));
            let chain_config = head_store.get_chain_config()?;
            let evm_config = EVMConfig::new_from_chain_config(&chain_config, &block.header);
            let chain_id = chain_config.chain_id;
            let base_blob_fee_per_gas =
                get_base_fee_per_blob_gas(block.header.excess_blob_gas, &evm_config)?;
            if let Some(done) = wave1_done {
                done.store(true, Ordering::Release);
            }

            let head_next = AtomicUsize::new(0);
            let head_abort = AtomicBool::new(false);
            let head_stopped = || {
                should_stop()
                    || head_abort.load(Ordering::Acquire)
                    || results.overlay.done.load(Ordering::Acquire)
            };
            let head_workers = (rayon::current_num_threads() / 3)
                .clamp(1, 3)
                .min(head_units.len());
            let tail_monster_abort = AtomicBool::new(false);

            let warm_prelaunch_unit =
                |unit: &WarmUnit<'_>,
                 keep_results: bool,
                 allow_upfront: bool,
                 extra_abort: Option<&AtomicBool>,
                 store_ref: &Arc<dyn Database>,
                 stack_pool: &mut Vec<Stack>,
                 memory_pool: &mut Vec<Memory>,
                 initcode_pool: &mut Vec<InitcodeBuffer>,
                 substate_pool: &mut Option<Substate>| {
                    let aborted = || {
                        head_stopped()
                            || extra_abort.is_some_and(|flag| flag.load(Ordering::Acquire))
                    };
                    if aborted() || results.passed(unit) {
                        return;
                    }
                    let exec_pos = results.executed.load(Ordering::Relaxed);
                    if unit
                        .positions
                        .iter()
                        .all(|&pos| pos < exec_pos || results.has_warmed(pos))
                    {
                        return;
                    }
                    // After an up-front discovery the run neither starts nor keeps
                    // reading once execution has reached the transaction.
                    let (rounds, upfront) = if allow_upfront {
                        head_upfront(unit)
                    } else {
                        (0, false)
                    };
                    // After an up-front discovery, the warming run stops as soon as
                    // execution reaches the transaction, even inside a loop over state it
                    // already holds.
                    let unit_stopped = || {
                        aborted()
                            || (upfront
                                && results
                                    .read_ahead
                                    .is_core0_active_or_past(unit.first_position()))
                    };
                    let (run_store, used_overlay): (Arc<dyn Database>, bool) = if upfront {
                        let outcome = Self::discover_heavy_tx_up_front(
                            results,
                            unit,
                            rounds,
                            store_ref,
                            &discovery_gas,
                            &|| aborted() || results.passed(unit),
                            &mut |view: Arc<DiscoveryDb>, stopped: &(dyn Fn() -> bool + Sync)| {
                                let mut db = GeneralizedDatabase::new(WarmingStore::wrap(
                                    view,
                                    Some(results),
                                ));
                                Self::run_tx_in_block_with_cancel(
                                    unit.txs[0],
                                    unit.sender,
                                    &block.header,
                                    &mut db,
                                    vm_type,
                                    base_blob_fee_per_gas,
                                    &mut Vec::new(),
                                    &mut Vec::new(),
                                    &mut Vec::new(),
                                    &mut None,
                                    true,
                                    true,
                                    crypto,
                                    evm_config,
                                    chain_id,
                                    None,
                                    Some(stopped),
                                )
                            },
                        );
                        let run_store = (outcome == UpfrontOutcome::Done)
                            .then(|| {
                                WarmingStore::until_reached(
                                    store_ref.clone(),
                                    results,
                                    unit.first_position(),
                                )
                            })
                            .flatten();
                        let Some(run_store) = run_store else {
                            return;
                        };
                        (run_store, false)
                    } else if !allow_upfront && unit.txs.len() == 1 && !unit.split {
                        // Mirror Wave-1's singleton overlay path so tail monsters launched after
                        // earlier transactions have committed read the latest overlay snapshot.
                        let cid = results.overlay.commit_id.load(Ordering::Acquire);
                        if cid > 1 {
                            (
                                Arc::new(OverlayDb::new(
                                    store_ref.clone(),
                                    results.overlay.clone(),
                                    cid,
                                )),
                                true,
                            )
                        } else {
                            (store_ref.clone(), false)
                        }
                    } else {
                        (store_ref.clone(), false)
                    };
                    let mut db = GeneralizedDatabase::new(run_store);
                    for (tx_in_unit_idx, (tx, &position)) in
                        unit.txs.iter().zip(&unit.positions).enumerate()
                    {
                        if aborted() {
                            break;
                        }
                        let tx_hash = if let Some(cache) = tx_cache_opt {
                            cache.tx_hash_at(txs, position, crypto)
                        } else {
                            tx.verified_canonical_hash(crypto)
                        };
                        if !keep_results {
                            let _wave1_unchecked_watch = ReadAheadWatch::start_wave1(results, None);
                            let _ = Self::run_tx_in_block_with_cancel(
                                tx,
                                unit.sender,
                                &block.header,
                                &mut db,
                                vm_type,
                                base_blob_fee_per_gas,
                                stack_pool,
                                memory_pool,
                                initcode_pool,
                                substate_pool,
                                true,
                                unit.split,
                                crypto,
                                evm_config,
                                chain_id,
                                None,
                                Some(&unit_stopped),
                            );
                            continue;
                        }
                        let in_flight = results.try_begin_in_flight(position);
                        let trigger_position = (allow_upfront
                            && unit.txs.len() == 1
                            && !unit.split
                            && tx.gas_limit() >= HEAVY_UNIT_GAS
                            && in_flight.is_some())
                        .then_some(position);
                        let _wave1_ra_watch =
                            ReadAheadWatch::start_wave1(results, trigger_position);
                        let coinbase_before = coinbase_balance(&mut db, block.header.coinbase).ok();
                        db.tx_reads = Some(TxReads::default());
                        let result = Self::run_tx_in_block_with_cancel(
                            tx,
                            unit.sender,
                            &block.header,
                            &mut db,
                            vm_type,
                            base_blob_fee_per_gas,
                            stack_pool,
                            memory_pool,
                            initcode_pool,
                            substate_pool,
                            false,
                            false,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                            Some(&unit_stopped),
                        );
                        match result {
                            Ok(Ok(report)) => {
                                if extra_abort.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                                    drop(in_flight);
                                    db.tx_reads = None;
                                    break;
                                }
                                let base_is_parent_store = !used_overlay && tx_in_unit_idx == 0;
                                let provenance = CaptureProvenance::new(
                                    tx_hash,
                                    unit.sender,
                                    block.header.parent_hash,
                                    chain_id,
                                    &evm_config,
                                    verified_header_hash,
                                );
                                let captured = coinbase_before.and_then(|cb| {
                                    WarmedTx::capture_with_cancel(
                                        &mut db,
                                        report,
                                        unit.sender,
                                        block.header.coinbase,
                                        cb,
                                        base_is_parent_store,
                                        Some(&store),
                                        None,
                                        provenance,
                                        crypto,
                                        &unit_stopped,
                                    )
                                });
                                if let Some(guard) = in_flight {
                                    guard.finish_if_not_aborted(captured, extra_abort);
                                }
                                db.tx_reads = None;
                            }
                            Ok(Err(VMError::TxValidation(err)))
                                if matches!(
                                    err.as_ref(),
                                    TxValidationError::InsufficientAccountFunds
                                        | TxValidationError::NonceMismatch { .. }
                                ) =>
                            {
                                drop(in_flight);
                                results.mark_needs_overlay_warm(position);
                                db.tx_reads = None;
                                let _wave1_unchecked_watch =
                                    ReadAheadWatch::start_wave1(results, None);
                                // Skip both balance and nonce validation on this storage-warming
                                // fallback (results are never captured) so transactions whose
                                // sender was both funded and nonce-bumped by an earlier tx
                                // (e.g. EIP-7702) still warm contract storage.
                                let _ = Self::run_tx_in_block_with_cancel(
                                    tx,
                                    unit.sender,
                                    &block.header,
                                    &mut db,
                                    vm_type,
                                    base_blob_fee_per_gas,
                                    stack_pool,
                                    memory_pool,
                                    initcode_pool,
                                    substate_pool,
                                    true,
                                    true,
                                    crypto,
                                    evm_config,
                                    chain_id,
                                    None,
                                    Some(&unit_stopped),
                                );
                            }
                            _ => {
                                drop(in_flight);
                                db.tx_reads = None;
                            }
                        }
                    }
                    if let Some(writes) = writes
                        && !aborted()
                    {
                        let mut visited = 0usize;
                        stream_speculative_writes_to_sink(&db, writes, &mut visited, &aborted);
                    }
                };

            let head_workers_done = AtomicUsize::new(0);
            let prelaunch_remaining = AtomicUsize::new(head_workers);
            struct DecrOnDrop<'a>(&'a AtomicUsize);
            impl Drop for DecrOnDrop<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let mut head_body_panic: Option<Box<dyn std::any::Any + Send + 'static>> = None;
            let scope_result = rayon::scope(|outer_scope| -> Result<(), EvmError> {
                // Start head workers first so `0..32` warming begins immediately with zero delay.
                for _ in 0..head_workers {
                    let head_units_ref = &head_units;
                    let head_first_split_ref = &head_first_split;
                    let head_next_ref = &head_next;
                    let head_workers_done_ref = &head_workers_done;
                    let prelaunch_remaining_ref = &prelaunch_remaining;
                    let head_store_ref = head_store.clone();
                    let warm_fn = &warm_prelaunch_unit;
                    outer_scope.spawn(move |_| {
                        let _prelaunch_guard = DecrOnDrop(prelaunch_remaining_ref);
                        let run_head = std::panic::AssertUnwindSafe(|| {
                            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
                            let mut memory_pool = Vec::with_capacity(1);
                            let mut initcode_pool = Vec::new();
                            let mut substate_pool: Option<Substate> = None;
                            loop {
                                let idx = head_next_ref.fetch_add(1, Ordering::Relaxed);
                                let Some(unit) = head_units_ref.get(idx) else {
                                    break;
                                };
                                let keep_results = !unit.split
                                    || head_first_split_ref.get(&unit.sender)
                                        == Some(&unit.first_position());
                                warm_fn(
                                    unit,
                                    keep_results,
                                    true,
                                    None,
                                    &head_store_ref,
                                    &mut stack_pool,
                                    &mut memory_pool,
                                    &mut initcode_pool,
                                    &mut substate_pool,
                                );
                            }
                        });
                        if let Err(payload) = std::panic::catch_unwind(run_head) {
                            dispose_panic_payload(payload);
                        }
                        if head_workers_done_ref.fetch_add(1, Ordering::AcqRel) + 1 == head_workers
                            && let Some(writes) = writes
                            && !head_stopped()
                            && let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    writes.on_event(WarmWritesEvent::Flush);
                                }))
                        {
                            dispose_panic_payload(payload);
                        }
                    });
                }

                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> Result<(), EvmError> {
                        // Dedicate one independent worker to pre-launch the largest multi-Mgas tail
                        // monster alongside `head_workers` + full-tail sender recovery so it finishes
                        // warming before Core 0 reaches it without displacing `0..32` head transactions
                        // or queuing other tail monsters behind it.
                        let tail_monster = if rayon::current_num_threads() >= 4 {
                            select_tail_monster_prelaunch(
                                txs,
                                HEAD_PRE_RECOVER_TXS,
                                &head_senders,
                                tx_cache_opt,
                                crypto,
                                &head_stopped,
                            )
                        } else {
                            None
                        };
                        let prelaunch_pos = tail_monster.as_ref().map(WarmUnit::first_position);
                        if let Some(unit) = tail_monster {
                            prelaunch_remaining.fetch_add(1, Ordering::AcqRel);
                            let prelaunch_remaining_ref = &prelaunch_remaining;
                            let head_store_ref = head_store.clone();
                            let warm_fn = &warm_prelaunch_unit;
                            let abort_ref = &tail_monster_abort;
                            outer_scope.spawn(move |_| {
                                let _prelaunch_guard = DecrOnDrop(prelaunch_remaining_ref);
                                let run_monster = std::panic::AssertUnwindSafe(|| {
                                    let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
                                    let mut memory_pool = Vec::with_capacity(1);
                                    let mut initcode_pool = Vec::new();
                                    let mut substate_pool: Option<Substate> = None;
                                    warm_fn(
                                        &unit,
                                        true,
                                        false,
                                        Some(abort_ref),
                                        &head_store_ref,
                                        &mut stack_pool,
                                        &mut memory_pool,
                                        &mut initcode_pool,
                                        &mut substate_pool,
                                    );
                                    if let Some(writes) = writes
                                        && !head_stopped()
                                        && !abort_ref.load(Ordering::Acquire)
                                    {
                                        writes.on_event(WarmWritesEvent::Flush);
                                    }
                                });
                                if let Err(payload) = std::panic::catch_unwind(run_monster) {
                                    dispose_panic_payload(payload);
                                }
                            });
                        }

                        let Some(tail_with_sender) = (match recover_tx_slice_senders_with_cache(
                            txs,
                            HEAD_PRE_RECOVER_TXS..txs.len(),
                            tx_cache_opt,
                            crypto,
                            false,
                            &head_stopped,
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                head_abort.store(true, Ordering::Release);
                                return Err(e);
                            }
                        }) else {
                            head_abort.store(true, Ordering::Release);
                            return Ok(());
                        };
                        let mut txs_with_sender = Vec::with_capacity(txs.len());
                        txs_with_sender.extend_from_slice(&head_with_sender);
                        txs_with_sender.extend_from_slice(&tail_with_sender);

                        let mut raw_tail_units = group_by_sender_offset(
                            &txs_with_sender[HEAD_PRE_RECOVER_TXS..],
                            HEAD_PRE_RECOVER_TXS,
                        );
                        // Coordinate exclusive ownership with Wave-1:
                        // - A singleton pre-launched monster is removed from `raw_tail_units` so Wave-1
                        //   never duplicates its up-front discovery or execution.
                        // - If its sender turns out to have multiple tail transactions, abort the
                        //   pre-launch worker so Wave-1 owns the whole sender group in strict nonce order
                        //   and mark the pre-launched position for Wave-2 overlay re-warming in case
                        //   Wave-1 observes the in-flight claim during the abort handoff.
                        raw_tail_units.retain_mut(|unit| {
                            if head_senders.contains(&unit.sender) {
                                unit.prior_head_sender = true;
                                for &pos in &unit.positions {
                                    results.mark_needs_overlay_warm(pos);
                                }
                                return true;
                            }
                            if let Some(mpos) = prelaunch_pos {
                                if unit.positions.len() == 1 && unit.positions[0] == mpos {
                                    return false;
                                }
                                if unit.positions.contains(&mpos) {
                                    tail_monster_abort.store(true, Ordering::Release);
                                    results.mark_needs_overlay_warm(mpos);
                                }
                            }
                            true
                        });
                        let tail_units = split_warm_monster_sender_groups(
                            raw_tail_units,
                            block.header.gas_limit,
                        );

                        Self::warm_units_discovering(
                            tail_units,
                            txs,
                            &txs_with_sender,
                            &block.header,
                            store.clone(),
                            vm_type,
                            crypto,
                            &should_stop,
                            cancel_store.clone(),
                            writes,
                            Some(results),
                            tx_cache_opt,
                            discovery,
                            false,
                            sampler,
                            &discovery_gas,
                            wave1_done,
                            None,
                            Some(Eip7702WarmHelper {
                                txs: &txs[HEAD_PRE_RECOVER_TXS..],
                                chain_id: block_chain_id,
                                fork: block_fork,
                                budget: &auth_budget,
                                prelaunch_remaining: Some(&prelaunch_remaining),
                            }),
                        )
                    },
                )) {
                    Ok(res) => res,
                    Err(payload) => {
                        head_abort.store(true, Ordering::Release);
                        head_body_panic = Some(payload);
                        Ok(())
                    }
                }
            });
            if let Some(payload) = head_body_panic {
                std::panic::resume_unwind(payload);
            }
            scope_result
        } else {
            let txs_with_sender = if txs.len() > HEAD_PRE_RECOVER_TXS {
                let Some(mut v) = recover_tx_slice_senders_with_cache(
                    txs,
                    0..HEAD_PRE_RECOVER_TXS,
                    tx_cache_opt,
                    crypto,
                    true,
                    &should_stop,
                )?
                else {
                    return Ok(());
                };
                let Some(tail) = recover_tx_slice_senders_with_cache(
                    txs,
                    HEAD_PRE_RECOVER_TXS..txs.len(),
                    tx_cache_opt,
                    crypto,
                    false,
                    &should_stop,
                )?
                else {
                    return Ok(());
                };
                v.extend(tail);
                v
            } else {
                let Some(v) = recover_tx_slice_senders_with_cache(
                    txs,
                    0..txs.len(),
                    tx_cache_opt,
                    crypto,
                    false,
                    &should_stop,
                )?
                else {
                    return Ok(());
                };
                v
            };

            // On a cold store, split heavy sender groups so their storage reads fan out in parallel;
            // on a warm store, keep ordinary heavy sender groups whole for speculative reuse and
            // split only extreme monster-tx groups.
            let units = if cold {
                split_heavy_sender_groups(
                    group_by_sender(&txs_with_sender),
                    rayon::current_num_threads(),
                )
            } else {
                split_warm_monster_sender_groups(
                    group_by_sender(&txs_with_sender),
                    block.header.gas_limit,
                )
            };

            if cold {
                // Up-front t=0 batched prefetch of statically-known block keys on a cold store
                // (senders, recipients, EIP-2930 access-list accounts+slots, EIP-7702 delegation
                // targets, system contracts, coinbase, withdrawals). Dedup before probing the cache
                // so hot addresses do not repeat cache reads, and wrap with `WarmingStore` so a
                // cancelled block stops immediately between chunks.
                const MAX_STATIC_PREFETCH_ACCOUNTS: usize = 2048;
                const MAX_STATIC_PREFETCH_SLOTS: usize = 4096;
                const MAX_STATIC_PREFETCH_SEEN_ACCOUNTS: usize = MAX_STATIC_PREFETCH_ACCOUNTS * 4;
                const MAX_STATIC_PREFETCH_SEEN_SLOTS: usize = MAX_STATIC_PREFETCH_SLOTS * 4;
                const MAX_STATIC_PREFETCH_TX_VISITS: usize = 4096;
                const MAX_STATIC_PREFETCH_ACCESS_ENTRIES: usize = 4096;
                const MAX_STATIC_PREFETCH_ACCESS_SLOTS: usize = 16384;
                const MAX_STATIC_PREFETCH_AUTH_VISITS: usize = 4096;
                const PREFETCH_ACCOUNT_CHUNK: usize = 64;
                const PREFETCH_SLOT_CHUNK: usize = 128;

                let prefetch_store =
                    WarmingStore::wrap_with_cancel(store.clone(), results, cancel_store.clone());
                let mut seen_accounts = ethrex_common::seeded_hash::SeededHashSet::default();
                let mut seen_slots = ethrex_common::seeded_hash::SeededHashSet::default();
                let mut prefetch_accounts: Vec<Address> = Vec::new();
                let mut prefetch_slots: Vec<(Address, H256)> = Vec::new();
                let mut record_account = |addr: Address| -> bool {
                    if prefetch_accounts.len() < MAX_STATIC_PREFETCH_ACCOUNTS
                        && seen_accounts.len() < MAX_STATIC_PREFETCH_SEEN_ACCOUNTS
                        && seen_accounts.insert(addr)
                        && prefetch_store.cached_account_state(addr).is_none()
                    {
                        prefetch_accounts.push(addr);
                    }
                    prefetch_accounts.len() < MAX_STATIC_PREFETCH_ACCOUNTS
                        && seen_accounts.len() < MAX_STATIC_PREFETCH_SEEN_ACCOUNTS
                };
                let mut record_slot = |addr: Address, key: H256| -> bool {
                    if prefetch_slots.len() < MAX_STATIC_PREFETCH_SLOTS
                        && seen_slots.len() < MAX_STATIC_PREFETCH_SEEN_SLOTS
                        && seen_slots.insert((addr, key))
                        && prefetch_store.cached_storage_value(addr, key).is_none()
                    {
                        prefetch_slots.push((addr, key));
                    }
                    prefetch_slots.len() < MAX_STATIC_PREFETCH_SLOTS
                        && seen_slots.len() < MAX_STATIC_PREFETCH_SEEN_SLOTS
                };

                let mut has_acct_cap = record_account(block.header.coinbase);
                for sys_addr in [
                    BEACON_ROOTS_ADDRESS.address,
                    HISTORY_STORAGE_ADDRESS.address,
                    WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
                    CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
                ] {
                    has_acct_cap = record_account(sys_addr);
                }

                let mut has_slot_cap = true;
                let mut access_entry_visits = 0usize;
                let mut access_slot_visits = 0usize;
                let mut auth_visits = 0usize;
                for (tx_idx, &(tx, sender)) in txs_with_sender.iter().enumerate() {
                    if tx_idx >= MAX_STATIC_PREFETCH_TX_VISITS
                        || (!has_acct_cap && !has_slot_cap)
                        || should_stop()
                    {
                        break;
                    }
                    if has_acct_cap {
                        has_acct_cap = record_account(sender);
                    }
                    if has_acct_cap && let TxKind::Call(to) = tx.to() {
                        has_acct_cap = record_account(to);
                    }
                    if (has_acct_cap || has_slot_cap)
                        && access_entry_visits < MAX_STATIC_PREFETCH_ACCESS_ENTRIES
                    {
                        for (addr, keys) in tx.access_list() {
                            if access_entry_visits >= MAX_STATIC_PREFETCH_ACCESS_ENTRIES
                                || (!has_acct_cap && !has_slot_cap)
                                || should_stop()
                            {
                                break;
                            }
                            access_entry_visits += 1;
                            if has_acct_cap {
                                has_acct_cap = record_account(*addr);
                            }
                            if has_slot_cap && access_slot_visits < MAX_STATIC_PREFETCH_ACCESS_SLOTS
                            {
                                for (slot_idx, &key) in keys.iter().enumerate() {
                                    if (slot_idx & 63 == 0 && should_stop())
                                        || access_slot_visits >= MAX_STATIC_PREFETCH_ACCESS_SLOTS
                                    {
                                        break;
                                    }
                                    access_slot_visits += 1;
                                    has_slot_cap = record_slot(*addr, key);
                                    if !has_slot_cap {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if has_acct_cap
                        && auth_visits < MAX_STATIC_PREFETCH_AUTH_VISITS
                        && let Some(auth_list) = tx.authorization_list()
                    {
                        for (idx, auth) in auth_list.iter().enumerate() {
                            if (idx & 63 == 0 && should_stop())
                                || auth_visits >= MAX_STATIC_PREFETCH_AUTH_VISITS
                            {
                                break;
                            }
                            auth_visits += 1;
                            has_acct_cap = record_account(auth.address);
                            if !has_acct_cap {
                                break;
                            }
                        }
                    }
                }
                if has_acct_cap {
                    for (idx, withdrawal) in block.body.withdrawals.iter().flatten().enumerate() {
                        if idx >= MAX_STATIC_PREFETCH_TX_VISITS
                            || (idx & 63 == 0 && should_stop())
                            || !record_account(withdrawal.address)
                        {
                            break;
                        }
                    }
                }
                let cold_wave1_done = AtomicBool::new(false);
                let auth_stop = || {
                    should_stop()
                        || cold_wave1_done.load(Ordering::Acquire)
                        || wave1_done.is_some_and(|d| d.load(Ordering::Acquire))
                };

                let (_, warmed) = rayon::join(
                    || {
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let mut acct_chunks =
                                    prefetch_accounts.chunks(PREFETCH_ACCOUNT_CHUNK);
                                let mut slot_chunks = prefetch_slots.chunks(PREFETCH_SLOT_CHUNK);
                                loop {
                                    if should_stop() {
                                        break;
                                    }
                                    let accts = acct_chunks.next();
                                    let slots = slot_chunks.next();
                                    if accts.is_none() && slots.is_none() {
                                        break;
                                    }
                                    match (accts, slots) {
                                        (Some(a), Some(s)) => {
                                            rayon::join(
                                                || {
                                                    if let Err(payload) = std::panic::catch_unwind(
                                                        std::panic::AssertUnwindSafe(|| {
                                                            if let Ok((_, counts)) = prefetch_store
                                                                .prefetch_accounts_batched(a, true)
                                                            {
                                                                sampler
                                                                    .record_static_counts(counts);
                                                            }
                                                        }),
                                                    ) {
                                                        dispose_panic_payload(payload);
                                                    }
                                                },
                                                || {
                                                    if let Err(payload) = std::panic::catch_unwind(
                                                        std::panic::AssertUnwindSafe(|| {
                                                            if let Ok(counts) = prefetch_store
                                                                .prefetch_storage_batched(s, true)
                                                            {
                                                                sampler
                                                                    .record_static_counts(counts);
                                                            }
                                                        }),
                                                    ) {
                                                        dispose_panic_payload(payload);
                                                    }
                                                },
                                            );
                                        }
                                        (Some(a), None) => {
                                            let Ok((_, counts)) =
                                                prefetch_store.prefetch_accounts_batched(a, true)
                                            else {
                                                break;
                                            };
                                            sampler.record_static_counts(counts);
                                        }
                                        (None, Some(s)) => {
                                            let Ok(counts) =
                                                prefetch_store.prefetch_storage_batched(s, true)
                                            else {
                                                break;
                                            };
                                            sampler.record_static_counts(counts);
                                        }
                                        (None, None) => break,
                                    }
                                }
                                // Follow-up AFTER static flat-KV reads finish (and strictly while
                                // Wave 1 is still running): warm uncached eligible EIP-7702
                                // authority signatures on this single CPU worker (stopping within
                                // a single recovery on Wave-1 completion or cancellation, with no
                                // blocking disk I/O that could delay `warm_handle.join()`).
                                if !auth_stop()
                                    && block_fork >= Fork::Prague
                                    && crypto.uses_global_recovery_cache()
                                {
                                    warm_eip7702_authorizations(
                                        txs,
                                        block_chain_id,
                                        block_fork,
                                        crypto,
                                        &auth_budget,
                                        1,
                                        &auth_stop,
                                    );
                                }
                            }))
                        {
                            dispose_panic_payload(payload);
                        }
                    },
                    || {
                        let _done_guard = SetBoolOnDrop(&cold_wave1_done);
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            Self::warm_units_discovering(
                                units,
                                txs,
                                &txs_with_sender,
                                &block.header,
                                store.clone(),
                                vm_type,
                                crypto,
                                &should_stop,
                                cancel_store.clone(),
                                writes,
                                results,
                                tx_cache_opt,
                                discovery,
                                cold,
                                sampler,
                                &discovery_gas,
                                wave1_done,
                                Some(&cold_wave1_done),
                                None,
                            )
                        })) {
                            Ok(res) => res,
                            Err(payload) => {
                                dispose_panic_payload(payload);
                                Err(EvmError::Custom(
                                    "warm_units_discovering panicked".to_string(),
                                ))
                            }
                        }
                    },
                );
                warmed
            } else {
                // Warm store: launch Wave-1 immediately on the calling thread without moving the
                // coordinator onto global Rayon; `run_wave1` spawns a single cancellable
                // spare-worker EIP-7702 helper only when a large Type-4 list is present and a
                // spare worker exists beyond Wave-1's active worker budget.
                Self::warm_units_discovering(
                    units,
                    txs,
                    &txs_with_sender,
                    &block.header,
                    store.clone(),
                    vm_type,
                    crypto,
                    &should_stop,
                    cancel_store,
                    writes,
                    results,
                    tx_cache_opt,
                    discovery,
                    cold,
                    sampler,
                    &discovery_gas,
                    wave1_done,
                    None,
                    Some(Eip7702WarmHelper {
                        txs,
                        chain_id: block_chain_id,
                        fork: block_fork,
                        budget: &auth_budget,
                        prelaunch_remaining: None,
                    }),
                )
            }
        };
        let discovery_disk_weight =
            sampler.discovery_disk_weight.load(Ordering::Relaxed) / CLASSIFIER_WEIGHT_SCALE;
        let discovery_warm_weight =
            sampler.discovery_warm_weight.load(Ordering::Relaxed) / CLASSIFIER_WEIGHT_SCALE;
        let zero_miss_probes = sampler.zero_miss_probes.load(Ordering::Relaxed);
        if let Some(owned) = owned_sampler {
            if let Some(results) = results {
                // Defer recording Core-0 execution reads and committing the classifier transition
                // until both warming and execution have completed (`WarmedTxs::finish_cold_classifier`).
                *results
                    .pending_sampler
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(owned);
            } else {
                owned.finish();
            }
        }
        ::tracing::debug!(
            block = block.header.number,
            cold,
            disk_read_share_ppm = COLD_STORE.disk_share_ppm(),
            discovery_disk_weight,
            discovery_warm_weight,
            zero_miss_probes,
            discovery_passes = discovery_gas.passes.load(Ordering::Relaxed),
            discovery_gas_used = discovery_gas.used.load(Ordering::Relaxed),
            discovery_passes_refused = discovery_gas.refused.load(Ordering::Relaxed),
            "Block warmer discovery"
        );
        if let Some(results) = results {
            let read_ahead = &results.read_ahead;
            if read_ahead.stats.posted.load(Ordering::Relaxed) > 0
                || read_ahead.stats.wave1_posted.load(Ordering::Relaxed) > 0
                || read_ahead.stats.upfront_rounds.load(Ordering::Relaxed) > 0
            {
                ::tracing::info!(
                    block = block.header.number,
                    "Reading ahead of execution: {}",
                    read_ahead.summary()
                );
            } else {
                ::tracing::debug!(
                    block = block.header.number,
                    "Reading ahead of execution: {}",
                    read_ahead.summary()
                );
            }
        }
        warmed
    }

    /// Speculatively executes an arbitrary transaction set against `header`'s
    /// parent state to warm shared caches (used by the mempool prewarmer and
    /// `warm_block`). Sequential within a sender group, parallel across groups.
    /// `should_stop` is polled before each sender group and again before each
    /// transaction, so cancellation latency is bounded by one transaction's
    /// execution. Execution results are discarded — only cache population
    /// matters.
    #[cfg(feature = "rayon")]
    pub fn warm_txs(
        txs_with_sender: &[(&Transaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), EvmError> {
        Self::warm_txs_capturing(
            txs_with_sender,
            header,
            store,
            vm_type,
            crypto,
            should_stop,
            should_stop,
            None,
            None,
        )
    }

    /// Like [`Self::warm_txs`], and when `captured` is `Some`, records reusable [`WarmedTx`]
    /// snapshots (tagged with [`PrewarmHeaderEnv`] and [`BlockEnvReads`]) into `captured` while
    /// skipping sender groups whose transactions were already captured earlier in the same slot.
    /// `should_stop` is checked at sender-group and transaction boundaries (e.g. deadline +
    /// bytecode budget + cancel), while `vm_should_stop` is passed into the per-JUMP cancel hook.
    /// When `max_workers` is `Some(n)`, concurrency on the global Rayon pool is capped to `n`
    /// workers so callers like the mempool prewarmer do not need a dedicated Rayon thread pool.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_txs_capturing(
        txs_with_sender: &[(&Transaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        vm_should_stop: &(dyn Fn() -> bool + Sync),
        captured: Option<&PrewarmedTxMap>,
        max_workers: Option<usize>,
    ) -> Result<(), EvmError> {
        Self::warm_txs_capturing_with_writes(
            txs_with_sender,
            header,
            store,
            vm_type,
            crypto,
            should_stop,
            vm_should_stop,
            captured,
            max_workers,
            None,
        )
    }

    /// Like [`Self::warm_txs_capturing`], also emitting each finished unit's dynamically
    /// discovered dirty storage slots and changed accounts into `writes` so the inter-slot
    /// mempool prewarmer can warm their trie paths directly without scanning `CachingDatabase`.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_txs_capturing_with_writes(
        txs_with_sender: &[(&Transaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        vm_should_stop: &(dyn Fn() -> bool + Sync),
        captured: Option<&PrewarmedTxMap>,
        max_workers: Option<usize>,
        writes: Option<&dyn WarmWritesSink>,
    ) -> Result<(), EvmError> {
        Self::warm_units(
            group_by_sender(txs_with_sender),
            header,
            store,
            vm_type,
            crypto,
            should_stop,
            vm_should_stop,
            captured,
            max_workers,
            writes,
        )
    }

    /// Like [`Self::warm_txs_capturing_with_writes`], accepting [`MempoolTransaction`] entries
    /// so precomputed admission hashes (`MempoolTransaction::tx_hash()`) are reused directly for
    /// skip checks and capture provenance without re-encoding or re-hashing unseeded transactions.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_mempool_txs_capturing_with_writes(
        txs_with_sender: &[(ethrex_common::types::MempoolTransaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        vm_should_stop: &(dyn Fn() -> bool + Sync),
        captured: Option<&PrewarmedTxMap>,
        max_workers: Option<usize>,
        writes: Option<&dyn WarmWritesSink>,
    ) -> Result<(), EvmError> {
        Self::warm_units(
            group_mempool_by_sender(txs_with_sender),
            header,
            store,
            vm_type,
            crypto,
            should_stop,
            vm_should_stop,
            captured,
            max_workers,
            writes,
        )
    }

    /// Discovers the reads of a heavy transaction, the only one of `unit`, as warming starts,
    /// whether or not the store's reads are cold. Runs up to `rounds` discovery rounds
    /// ([`ReadAhead::discovery_round`]) over the block's cache at the parent state:
    /// - each rerun, retries included, draws on the block's up-front rerun budget
    ///   ([`HEAVY_UPFRONT_DISCOVERY_RERUNS`]) and is charged to the block's discovery gas;
    /// - the keys found are charged to Wave 1's read-ahead key and slot budgets and fetched in
    ///   small batches ([`fetch_misses_in_chunks`]) that stop once execution passes the
    ///   transaction, without feeding the cold-store classifier;
    /// - a round that finds no key an earlier round did not (the transaction's state is in
    ///   memory, or what is left could not be warmed), a follow-up round with a low yield of new
    ///   keys ([`upfront_round_continues`]), or a budget falling short ends it.
    ///
    /// While it runs, a read-ahead execution posts for the same transaction waits for it
    /// ([`ReadAhead::begin_upfront`]). Execution reaching the transaction, or `stopped`, cancels
    /// the rerun in progress and ends the discovery with [`UpfrontOutcome::Overtaken`], which is
    /// also what it returns when that happened by the time it ends: nothing more should be run
    /// for the transaction then.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn discover_heavy_tx_up_front(
        results: &WarmedTxs,
        unit: &WarmUnit<'_>,
        rounds: usize,
        store: &Arc<dyn Database>,
        discovery_gas: &DiscoveryGas,
        stopped: &(dyn Fn() -> bool + Sync),
        rerun: &mut HeavyTxRerun<'_>,
    ) -> UpfrontOutcome {
        let read_ahead = &results.read_ahead;
        let position = unit.first_position();
        let Some(_running) = read_ahead.begin_upfront(position) else {
            return UpfrontOutcome::Overtaken;
        };
        let overtaken = || stopped() || read_ahead.is_core0_active_or_past(position);
        // Checked as the discovery ends, so the warming run that follows a `Done` never starts
        // once execution has reached the transaction.
        let finish = || {
            if overtaken() {
                UpfrontOutcome::Overtaken
            } else {
                UpfrontOutcome::Done
            }
        };
        let gas_limit = unit.gas_limit();
        let fetch_store = WarmingStore::until_executed(store.clone(), results, position);
        let view_base = || -> Arc<dyn Database> { store.clone() };
        let mut round_rerun = |view: Arc<DiscoveryDb>| rerun(view, &overtaken);
        // Keys an earlier round found are missing again only when their fetch failed or the
        // cache did not keep them: fetching them again would not warm them, and counting them
        // would keep a discovery going on keys it cannot warm.
        let mut seen = WarmMisses::default();
        for round in 0..rounds {
            if overtaken() {
                return UpfrontOutcome::Overtaken;
            }
            let Some(mut misses) = read_ahead.discovery_round(
                true,
                RerunBudget::Upfront {
                    read_ahead,
                    gas: discovery_gas,
                },
                gas_limit,
                &view_base,
                &mut round_rerun,
                &overtaken,
            ) else {
                return finish();
            };
            misses.retain_unseen(&mut seen);
            let found = misses.len();
            if found == 0 {
                return finish();
            }
            let (misses, all_granted) = read_ahead.grant(true, misses);
            read_ahead
                .stats
                .upfront_rounds
                .fetch_add(1, Ordering::Relaxed);
            add_stat(&read_ahead.stats.upfront_keys, misses.len());
            add_stat(&read_ahead.stats.upfront_slots, misses.slots.len());
            if !fetch_misses_in_chunks(&fetch_store, misses, &overtaken) {
                return UpfrontOutcome::Overtaken;
            }
            if !upfront_round_continues(round, found, all_granted) {
                return finish();
            }
        }
        finish()
    }

    /// Warms units in parallel, each one finding its reads before it waits on the store.
    ///
    /// A unit first runs against a [`DiscoveryDb`], which answers keys missing from the cache
    /// as absent and records them; the recorded keys are fetched together on the I/O pool and
    /// the unit runs again, reaching further into its transactions each time. A run that
    /// records nothing read only cached state, so it was the unit's warming. A unit still
    /// finding keys after [`DISCOVERY_PASSES`] runs against the store as before. Units loop
    /// independently, so a short unit never waits for a long one.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn warm_units_discovering(
        units: Vec<WarmUnit<'_>>,
        block_txs: &[Transaction],
        txs_with_sender: &[(&Transaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        cancel_store: Option<Arc<AtomicBool>>,
        writes: Option<&dyn WarmWritesSink>,
        results: Option<&WarmedTxs>,
        tx_cache: Option<&BlockTxCache>,
        discovery: bool,
        cold: bool,
        sampler: &BlockReadSampler<'_>,
        discovery_gas: &DiscoveryGas,
        wave1_done: Option<&AtomicBool>,
        wave1_boundary_done: Option<&AtomicBool>,
        eip7702_helper: Option<Eip7702WarmHelper<'_>>,
    ) -> Result<(), EvmError> {
        // Retain the original unwrapped parent `Arc<dyn Database>` before `WarmingStore::wrap`
        // so Wave-1 and Wave-2 captures record the exact same parent store identity that Core 0
        // executes against and keep the zero-lookup same-store replay fast path.
        let parent_store = Arc::clone(&store);
        if let Some(results) = results {
            results.set_parent_store(&parent_store);
        }
        // Once execution finishes, refuse all store reads so in-flight warming and fetches stop
        // immediately rather than delaying `warm_handle.join()` — even when `results` is `None`
        // (L2 or BAL sequential warming).
        let store = WarmingStore::wrap_with_cancel(store, results, cancel_store.clone());
        let local_abort = AtomicBool::new(false);
        let stopped = || {
            local_abort.load(Ordering::Acquire)
                || should_stop()
                || results.is_some_and(|results| results.overlay.done.load(Ordering::Acquire))
        };
        let chain_config = store.get_chain_config()?;
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
        let chain_id = chain_config.chain_id;
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;
        let results =
            results.filter(|_| matches!(vm_type, VMType::L1) && crypto.is_native_crypto());
        let verified_header_hash = results
            .is_some()
            .then(|| header.compute_block_hash(&NativeCrypto));

        let fast_cpus = ethrex_common::utils::effective_fast_cpus();
        let discover = discovery && cold;
        // On a warm store the warmer is not competing for cold NVMe IOPS, so release the
        // concurrent merkleizer immediately to flush storage tries in parallel with execution
        // instead of dumping all storage flushes into the post-exec drain.
        if !discover && let Some(done) = wave1_done {
            done.store(true, Ordering::Release);
        }
        // Only overlap speculative trie-path prefetch with execution when reads are cold (`discover`)
        // or the host has >= 24 fast CPUs with spare cores (`warm_store_trie_prefetch_enabled`).
        // On <= 16-CPU hosts with a warm flat-KV store (`nuc6t`, `s6`, `ccd16`), skipping mid-exec
        // trie sweeps avoids stealing CPU from Core 0 / Wave-1 / Wave-2.
        let writes = writes.filter(|_| discover || warm_store_trie_prefetch_enabled(fast_cpus));
        // Workers take units in order from a shared counter, so units start in the order
        // they were sorted: a parallel iterator would split the list and start halfway in.
        let next = std::sync::atomic::AtomicUsize::new(0);
        // A split-out transaction runs against the parent state, which is the state execution
        // finds only for its sender's first transaction of the block (excluding senders that
        // already had an earlier transaction in the warm-store head slice).
        let mut first_split: FxHashMap<Address, usize> = FxHashMap::default();
        for unit in units
            .iter()
            .filter(|unit| unit.split && !unit.prior_head_sender)
        {
            let first = first_split.entry(unit.sender).or_insert(usize::MAX);
            *first = (*first).min(unit.first_position());
        }
        if let Some(results) = results {
            for unit in units.iter().filter(|unit| unit.split) {
                if unit.prior_head_sender
                    || first_split.get(&unit.sender) != Some(&unit.first_position())
                {
                    results.mark_needs_overlay_warm(unit.first_position());
                }
            }
        }
        let passed = |unit: &WarmUnit<'_>| results.is_some_and(|results| results.passed(unit));
        let warm_one = |stack_pool: &mut Vec<Stack>,
                        memory_pool: &mut Vec<Memory>,
                        initcode_pool: &mut Vec<InitcodeBuffer>,
                        substate_pool: &mut Option<Substate>,
                        unit: &WarmUnit<'_>,
                        passes: usize,
                        upfront: bool| {
            // Keep the unfiltered block handle for Wave-1 read sampling so later units of a
            // split heavy sender still feed the cold-store classifier even though their results
            // are not published for reuse.
            let block_results = results;
            // For a tail unit whose sender already appeared in the head slice, capture results
            // only if Core 0 has already committed that sender's expected starting nonce on the
            // live overlay; otherwise warm caches/precompiles unchecked and let Wave 2 re-warm.
            let prior_overlay_cid = if unit.prior_head_sender
                && let Some(r) = results
                && let Some(first_tx) = unit.txs.first()
            {
                let cid = r.overlay.commit_id.load(Ordering::Acquire);
                if cid > 0
                    && r.overlay
                        .log
                        .read()
                        .ok()
                        .and_then(|log| log.latest_account(unit.sender, cid))
                        .is_some_and(|a| a.nonce == first_tx.nonce())
                {
                    Some(cid)
                } else {
                    None
                }
            } else {
                None
            };
            // A whole sender group runs each transaction after the ones before it, as execution
            // will, so its results are kept for execution to take.
            let results = results.filter(|_| {
                if unit.prior_head_sender {
                    prior_overlay_cid.is_some()
                } else {
                    !unit.split || first_split.get(&unit.sender) == Some(&unit.first_position())
                }
            });
            let keep_results = results.is_some();
            // Without discovery a run reads the store itself, so each result is ready as its
            // transaction ends; a discovery pass only knows at its end whether it read the
            // parent state.
            // After an up-front discovery, the warming run stops as soon as execution reaches the
            // transaction, even inside a loop over state it already holds.
            let run_stopped = || {
                stopped()
                    || (upfront
                        && block_results.is_some_and(|block| {
                            block
                                .read_ahead
                                .is_core0_active_or_past(unit.first_position())
                        }))
            };
            let mut run = |db: &mut GeneralizedDatabase,
                           disable_nonce_check: bool,
                           publish: bool,
                           using_parent_store: bool| {
                let mut warmed = Vec::new();
                let mut gas_used = 0_u64;
                let mut completed = true;
                for (tx_in_unit_idx, (tx, &position)) in
                    unit.txs.iter().zip(&unit.positions).enumerate()
                {
                    if stopped() {
                        completed = false;
                        break;
                    }
                    // Pre-populate per-block `tx_hash` cache (or `tx.hash`'s OnceLock when no
                    // `WarmedTxs` is attached) on parallel warmer threads so execution does not
                    // pay serial Keccak hashing for every transaction's breakdown.
                    if publish {
                        if let Some(cache) = tx_cache {
                            let _ = cache.tx_hash_at(block_txs, position, crypto);
                        } else {
                            let _ = tx.hash(crypto);
                        }
                    }
                    if keep_results {
                        // The balance check stays on: turning it off also skips charging the
                        // sender, which would leave its balance wrong.
                        let in_flight = if publish {
                            results.and_then(|results| results.try_begin_in_flight(position))
                        } else {
                            None
                        };
                        // Whenever running against the backing store (`publish == true`, both
                        // warm-store ordinary Wave-1 and discovery fallbacks), sample Wave-1
                        // backing-store reads for the cold-store classifier (even when `results`
                        // is `None`, e.g. Amsterdam `--no-bal-prefetch --no-bal-parallel-exec`),
                        // and trigger Wave-1 read-ahead on heavy single-tx units when `passes == 0`.
                        let trigger_position = ((passes == 0 || upfront)
                            && publish
                            && unit.txs.len() == 1
                            && !unit.split
                            && tx.gas_limit() >= HEAVY_UNIT_GAS
                            && in_flight.is_some())
                        .then_some(position);
                        let _wave1_ra_watch = if publish {
                            block_results.map(|r| ReadAheadWatch::start_wave1(r, trigger_position))
                        } else {
                            None
                        };
                        let _wave1_direct_scope = (publish && block_results.is_none()).then(|| {
                            struct DirectWave1Scope<'a> {
                                scope: ethrex_common::utils::backend_read_metrics::Scope,
                                sampler: &'a BlockReadSampler<'a>,
                            }
                            impl Drop for DirectWave1Scope<'_> {
                                fn drop(&mut self) {
                                    let (disk, total) = self.scope.take();
                                    self.sampler.record_wave1_reads(disk, total);
                                }
                            }
                            DirectWave1Scope {
                                scope: ethrex_common::utils::backend_read_metrics::Scope::enter(),
                                sampler,
                            }
                        });
                        let coinbase_before = coinbase_balance(db, header.coinbase).ok();
                        db.tx_reads = Some(TxReads::default());
                        let result = Self::run_tx_in_block_with_cancel(
                            tx,
                            unit.sender,
                            header,
                            db,
                            vm_type,
                            base_blob_fee_per_gas,
                            stack_pool,
                            memory_pool,
                            initcode_pool,
                            substate_pool,
                            false,
                            disable_nonce_check,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                            Some(&run_stopped),
                        );
                        match result {
                            Ok(Ok(report)) => {
                                gas_used = gas_used.saturating_add(report.gas_used);
                                let base_is_parent_store =
                                    using_parent_store && tx_in_unit_idx == 0;
                                let tx_hash = match tx_cache {
                                    Some(cache) => cache.tx_hash_at(block_txs, position, crypto),
                                    None => tx.verified_canonical_hash(crypto),
                                };
                                let provenance = CaptureProvenance::new(
                                    tx_hash,
                                    unit.sender,
                                    header.parent_hash,
                                    chain_id,
                                    &evm_config,
                                    verified_header_hash,
                                );
                                let captured = coinbase_before.and_then(|coinbase_before| {
                                    WarmedTx::capture_with_cancel(
                                        db,
                                        report,
                                        unit.sender,
                                        header.coinbase,
                                        coinbase_before,
                                        base_is_parent_store,
                                        Some(&parent_store),
                                        None,
                                        provenance,
                                        crypto,
                                        &run_stopped,
                                    )
                                });
                                if let Some(guard) = in_flight {
                                    guard.finish(captured);
                                } else if !publish && let Some(result) = captured {
                                    warmed.push((position, result));
                                }
                                db.tx_reads = None;
                                continue;
                            }
                            // Checked before anything changed: warm it unchecked and mark it for
                            // Wave-2 overlay re-warming in case an earlier tx funds this sender.
                            Ok(Err(VMError::TxValidation(err)))
                                if matches!(
                                    err.as_ref(),
                                    TxValidationError::InsufficientAccountFunds
                                ) =>
                            {
                                completed = false;
                                drop(in_flight);
                                if publish && let Some(results) = results {
                                    results.mark_needs_overlay_warm(position);
                                }
                                db.tx_reads = None;
                            }
                            _ => {
                                completed = false;
                                drop(in_flight);
                                db.tx_reads = None;
                                gas_used = gas_used.saturating_add(tx.gas_limit());
                                continue;
                            }
                        }
                    }
                    let _wave1_unchecked_watch = if publish {
                        block_results.map(|r| ReadAheadWatch::start_wave1(r, None))
                    } else {
                        None
                    };
                    let _wave1_unchecked_direct_scope =
                        (publish && block_results.is_none()).then(|| {
                            struct DirectWave1Scope<'a> {
                                scope: ethrex_common::utils::backend_read_metrics::Scope,
                                sampler: &'a BlockReadSampler<'a>,
                            }
                            impl Drop for DirectWave1Scope<'_> {
                                fn drop(&mut self) {
                                    let (disk, total) = self.scope.take();
                                    self.sampler.record_wave1_reads(disk, total);
                                }
                            }
                            DirectWave1Scope {
                                scope: ethrex_common::utils::backend_read_metrics::Scope::enter(),
                                sampler,
                            }
                        });
                    let report = Self::run_tx_in_block_with_cancel(
                        tx,
                        unit.sender,
                        header,
                        db,
                        vm_type,
                        base_blob_fee_per_gas,
                        stack_pool,
                        memory_pool,
                        initcode_pool,
                        substate_pool,
                        true,
                        disable_nonce_check,
                        crypto,
                        evm_config,
                        chain_id,
                        None,
                        Some(&run_stopped),
                    );
                    gas_used = gas_used.saturating_add(match report {
                        Ok(Ok(r)) => r.gas_used,
                        _ => {
                            completed = false;
                            tx.gas_limit()
                        }
                    });
                }
                (warmed, gas_used, completed)
            };
            let unit_gas = unit.gas_limit();
            if upfront && let Some(block) = block_results {
                let outcome = Self::discover_heavy_tx_up_front(
                    block,
                    unit,
                    passes,
                    &store,
                    discovery_gas,
                    &|| stopped() || passed(unit),
                    &mut |view: Arc<DiscoveryDb>, stopped: &(dyn Fn() -> bool + Sync)| {
                        let mut db = GeneralizedDatabase::new(WarmingStore::wrap_with_cancel(
                            view,
                            block_results,
                            cancel_store.clone(),
                        ));
                        Self::run_tx_in_block_with_cancel(
                            unit.txs[0],
                            unit.sender,
                            header,
                            &mut db,
                            vm_type,
                            base_blob_fee_per_gas,
                            &mut Vec::new(),
                            &mut Vec::new(),
                            &mut Vec::new(),
                            &mut None,
                            true,
                            true,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                            Some(stopped),
                        )
                    },
                );
                // Execution got to the transaction first: warming it now would only take cores
                // and reads from what execution needs next.
                if outcome == UpfrontOutcome::Overtaken {
                    return;
                }
            }
            // An up-front discovery replaces the passes below; the run that follows them reads
            // what it found from the cache.
            let passes = if upfront { 0 } else { passes };
            for pass_idx in 0..passes {
                if stopped() || passed(unit) {
                    return;
                }
                if !discovery_gas.claim(unit_gas) {
                    break;
                }
                let pass_start = std::time::Instant::now();
                let probe_backend_scope =
                    ethrex_common::utils::backend_read_metrics::Scope::enter();
                let view = Arc::new(DiscoveryDb::new(store.clone()));
                let mut db = GeneralizedDatabase::new(WarmingStore::wrap_with_cancel(
                    view.clone(),
                    results,
                    cancel_store.clone(),
                ));
                // Absent answers can leave the sender's nonce wrong.
                let (warmed, pass_gas, completed) = run(&mut db, true, false, true);
                let (probe_disk_reads, probe_total_reads) = probe_backend_scope.take();
                drop(probe_backend_scope);
                if probe_total_reads > 0 {
                    // Uncached `BLOCKHASH` header reads bypass `DiscoveryDb`'s miss sets; record
                    // both fast and slow reads so slow lookups suppress warm-probe votes while
                    // fast header reads remain in the Wave-1 denominator.
                    sampler.record_wave1_reads(probe_disk_reads, probe_total_reads);
                }
                discovery_gas.settle(unit_gas, pass_gas);
                if stopped() {
                    return;
                }
                let pass_elapsed = pass_start.elapsed();
                let misses = view.take_misses();
                if misses.is_empty() {
                    // Count completed first-pass zero-miss hits on keys resident across blocks
                    // as warm-store evidence (requiring every tx in the unit to finish executing
                    // with no slow backing-store header reads so validation halts, early aborts,
                    // or cold `BLOCKHASH` reads never vote warm).
                    if pass_idx == 0 && completed && probe_disk_reads == 0 {
                        let observed = view.observed_reads();
                        if observed > 0 {
                            sampler.record_warm_probe(observed);
                        }
                    }
                    // Only discard a zero-miss parent-state run if an earlier tx actually
                    // invalidated one of its reads in the live overlay (avoid throwing away
                    // non-conflicting transactions just because `prepare_block` set `cid == 1`).
                    let stale_on_overlay = unit.txs.len() == 1
                        && !unit.split
                        && results.is_some_and(|r| {
                            let cid = r.overlay.commit_id.load(Ordering::Acquire);
                            cid > 0
                                && warmed.first().is_some_and(|(_, w)| {
                                    r.overlay.log.read().is_ok_and(|log| {
                                        w.is_stale_with_log(&log, cid, header.coinbase)
                                    })
                                })
                        });
                    if stale_on_overlay {
                        break;
                    }
                    // Every read came from the cache, so these ran on the parent state.
                    if let Some(results) = results {
                        warmed
                            .into_iter()
                            .for_each(|(position, warmed)| results.put(position, warmed));
                    }
                    if let Some(writes) = writes
                        && !stopped()
                    {
                        let mut visited = 0usize;
                        stream_speculative_writes_to_sink(&db, writes, &mut visited, &stopped);
                    }
                    return;
                }
                let miss_count = misses.len();
                fetch_misses(&store, misses, FetchSampling::Global(sampler), false);
                if pass_elapsed >= std::time::Duration::from_millis(DISCOVERY_SLOW_PASS_MS)
                    && miss_count < DISCOVERY_MIN_SLOW_PASS_MISSES
                {
                    break;
                }
            }
            // Only read through `OverlayDb` once user transactions have committed (`cid > 1`),
            // avoiding `overlay.log.read()` contention on Core 0 when only `prepare_block`
            // system contracts (`cid == 1`) have published.
            let (base_store, using_parent_store): (Arc<dyn Database>, bool) = if let Some(cid) =
                prior_overlay_cid
                && let Some(results) = results
            {
                (
                    Arc::new(OverlayDb::new(store.clone(), results.overlay.clone(), cid)),
                    false,
                )
            } else if let Some(results) = results
                && unit.txs.len() == 1
                && !unit.split
            {
                let cid = results.overlay.commit_id.load(Ordering::Acquire);
                if cid > 1 {
                    (
                        Arc::new(OverlayDb::new(store.clone(), results.overlay.clone(), cid)),
                        true,
                    )
                } else {
                    (store.clone(), true)
                }
            } else {
                (store.clone(), true)
            };
            // After an up-front discovery the run neither starts nor keeps reading once execution
            // has reached the transaction, which it may have done since the discovery ended:
            // execution would be running it beside the run. The guard sits outside the overlay,
            // so reads the overlay answers stop too.
            let run_store = match block_results {
                Some(block) if upfront => {
                    match WarmingStore::until_reached(base_store, block, unit.first_position()) {
                        Some(run_store) => run_store,
                        None => return,
                    }
                }
                _ => base_store,
            };
            let mut db = GeneralizedDatabase::new(run_store);
            let disable_nonce_check =
                prior_overlay_cid.is_none() && (unit.split || unit.prior_head_sender);
            let _ = run(&mut db, disable_nonce_check, true, using_parent_store);
            if let Some(writes) = writes
                && !stopped()
            {
                let mut visited = 0usize;
                stream_speculative_writes_to_sink(&db, writes, &mut visited, &stopped);
            }
        };
        // Units are taken in block order, except that a subset of lanes start on the heaviest
        // units (see [`heavy_unit_priority`]).
        let mut heavy: Vec<usize> = (0..units.len())
            .filter(|&i| units[i].gas_limit() >= HEAVY_UNIT_GAS)
            .collect();
        heavy.sort_by_key(|&i| {
            let unit = &units[i];
            let (_, upfront) = unit_discovery_passes(
                discovery,
                discover,
                results.is_some() && unit.txs.len() == 1 && !unit.split,
                unit.gas_limit(),
                false,
            );
            heavy_unit_priority(unit.first_position(), unit.gas_limit(), upfront)
        });
        let claimed: Vec<std::sync::atomic::AtomicBool> = units
            .iter()
            .map(|_| std::sync::atomic::AtomicBool::new(false))
            .collect();
        let next_heavy = std::sync::atomic::AtomicUsize::new(0);
        // Run Wave-2 conflict re-warming concurrently on its dedicated pool on >= 8-fast-CPU hosts
        // when `n_txs > 4` (Tier-3 read-ahead runs on its own dedicated 2-thread pool for all block
        // sizes, so Wave-2 never needs to park idle workers on small blocks). Acquire the Wave-2
        // lease BEFORE sizing `wave1_budget` so a contending block that skips Wave-2 does not
        // unnecessarily surrender Wave-1 workers.
        let concurrent_wave2 =
            results.is_some() && txs_with_sender.len() > 4 && fast_cpus >= 8 && !stopped();
        let mut concurrent_wave2_lease = if concurrent_wave2 {
            try_acquire_wave2_rewarm_pool()
        } else {
            None
        };
        let wave2_reserve = concurrent_wave2_lease
            .as_ref()
            .map_or(0, |(pool, _)| pool.current_num_threads());
        let wave1_budget = if fast_cpus <= 4 {
            fast_cpus.saturating_sub(1).max(1)
        } else if fast_cpus <= 16 {
            fast_cpus.saturating_sub(2 + wave2_reserve).max(1)
        } else {
            fast_cpus.saturating_sub(1 + wave2_reserve).max(1)
        };
        let num_workers = rayon::current_num_threads().min(wave1_budget).max(1);
        // Reserve 2/3 of Wave-1 workers for strict block-order front-running (`unit[0], unit[1], ...`)
        // so Core 0 does not race ahead of the warmer on private top-of-block transactions.
        let heavy_lane_workers = (num_workers / 3).clamp(1, 4).min(num_workers);
        let wave1_finished = AtomicUsize::new(0);
        let wave1_signal_at = (num_workers / 2).max(1);
        let n_txs = txs_with_sender.len();
        // Tier-3 in-flight execution read-ahead: when Core 0 (or a warm-store heavy Wave-1 worker)
        // hits repeated cold disk reads, a dedicated read-ahead thread reruns the transaction over
        // the committed overlay to discover and batch-fetch its remaining cold keys in parallel.
        let read_ahead = |position: usize,
                          is_wave1: bool,
                          stack_pool: &mut Vec<Stack>,
                          memory_pool: &mut Vec<Memory>,
                          initcode_pool: &mut Vec<InitcodeBuffer>,
                          substate_pool: &mut Option<Substate>| {
            let Some(results) = results else {
                return;
            };
            let Some(&(tx, sender)) = txs_with_sender.get(position) else {
                return;
            };
            let read_ahead = &results.read_ahead;
            let stats = &read_ahead.stats;
            let gas_limit = tx.gas_limit();
            let max_rounds = if is_wave1 {
                MAX_WAVE1_READ_AHEAD_ROUNDS
            } else {
                MAX_READ_AHEAD_ROUNDS
            };
            let ra_stopped = || {
                stopped()
                    || read_ahead.executed_past(position)
                    || results.overlay.done.load(Ordering::Acquire)
                    || (is_wave1
                        && (!results.is_in_flight(position)
                            || read_ahead.is_core0_active_or_past(position)))
            };
            // An up-front discovery of this transaction may still be running: wait for it rather
            // than run a second discovery beside it, then read ahead for whatever it left.
            while read_ahead.upfront_running(position) {
                if ra_stopped() {
                    return;
                }
                std::thread::sleep(UPFRONT_WAIT_RECHECK);
            }
            let fetch_store = WarmingStore::until_executed(store.clone(), results, position);
            let view_base = || -> Arc<dyn Database> {
                let committed = results.overlay.commit_id.load(Ordering::Acquire);
                Arc::new(OverlayDb::new(
                    store.clone(),
                    results.overlay.clone(),
                    committed,
                ))
            };
            let mut rerun = |view: Arc<DiscoveryDb>| {
                let mut db =
                    GeneralizedDatabase::new(WarmingStore::until_executed(view, results, position));
                Self::run_tx_in_block_with_cancel(
                    tx,
                    sender,
                    header,
                    &mut db,
                    vm_type,
                    base_blob_fee_per_gas,
                    stack_pool,
                    memory_pool,
                    initcode_pool,
                    substate_pool,
                    true,
                    true,
                    crypto,
                    evm_config,
                    chain_id,
                    None,
                    Some(&ra_stopped),
                )
            };
            for _ in 0..max_rounds {
                if ra_stopped() {
                    return;
                }
                let Some(misses) = read_ahead.discovery_round(
                    is_wave1,
                    read_ahead.lane_gas(is_wave1),
                    gas_limit,
                    &view_base,
                    &mut rerun,
                    &ra_stopped,
                ) else {
                    return;
                };
                let found = misses.len();
                if found == 0 {
                    return;
                }
                let (misses, all_granted) = read_ahead.grant(is_wave1, misses);
                stats.rounds.fetch_add(1, Ordering::Relaxed);
                add_stat(&stats.slots, misses.slots.len());
                add_stat(&stats.accounts, misses.accounts.len());
                let start = std::time::Instant::now();
                // Tier-3 only triggers on cold outlier txs; never let it vote in the global
                // cold-store classifier and trip full-block cold discovery on later blocks.
                fetch_misses(&fetch_store, misses, FetchSampling::LocalOnly, true);
                add_stat(
                    &stats.io_nanos,
                    usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX),
                );
                if found < READ_AHEAD_MIN_ROUND_MISSES || !all_granted {
                    return;
                }
            }
        };
        let worker = |lane: usize| {
            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
            let mut memory_pool = Vec::with_capacity(1);
            let mut initcode_pool = Vec::new();
            let mut substate_pool: Option<Substate> = None;
            let mut take = |i: usize| {
                if claimed[i].swap(true, Ordering::Relaxed) {
                    return;
                }
                let unit = &units[i];
                if passed(unit) {
                    return;
                }
                // Skip units whose remaining unexecuted transactions are already seeded from the
                // inter-slot mempool prewarmer (treating already-executed prefixes as done).
                if let Some(results) = results {
                    let exec_pos = results.executed.load(Ordering::Relaxed);
                    if unit
                        .positions
                        .iter()
                        .all(|&pos| pos < exec_pos || results.has_warmed(pos))
                    {
                        return;
                    }
                }
                // A tail unit whose sender also sent a head transaction is not a warm-store
                // probe: its run does not read the parent state alone.
                let (passes, upfront) = unit_discovery_passes(
                    discovery,
                    discover,
                    results.is_some() && unit.txs.len() == 1 && !unit.split,
                    unit.gas_limit(),
                    !unit.prior_head_sender && i.is_multiple_of(DISCOVERY_PROBE_EVERY),
                );
                warm_one(
                    &mut stack_pool,
                    &mut memory_pool,
                    &mut initcode_pool,
                    &mut substate_pool,
                    unit,
                    passes,
                    upfront,
                );
            };
            if lane < heavy_lane_workers {
                while let Some(&i) = heavy.get(next_heavy.fetch_add(1, Ordering::Relaxed)) {
                    if stopped() {
                        break;
                    }
                    take(i);
                }
            }
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= units.len() || stopped() {
                    break;
                }
                take(i);
            }
            // As soon as half the workers finish Wave 1, all units have been claimed and
            // spare global Rayon cores are free — flush any pending speculative trie-warm
            // batch first, then release the concurrent merkleizer immediately rather than
            // waiting on a single straggler heavy transaction.
            if wave1_finished.fetch_add(1, Ordering::AcqRel) + 1 == wave1_signal_at {
                if let Some(writes) = writes {
                    writes.on_event(WarmWritesEvent::Flush);
                }
                if let Some(done) = wave1_done {
                    done.store(true, Ordering::Release);
                }
            }
        };
        let run_wave1 = || {
            let wave1_remaining = AtomicUsize::new(num_workers);
            let eip7702_claimed = AtomicBool::new(false);
            struct DecrSignalOnDrop<'a> {
                remaining: &'a AtomicUsize,
                boundary_done: Option<&'a AtomicBool>,
            }
            impl Drop for DecrSignalOnDrop<'_> {
                fn drop(&mut self) {
                    if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1
                        && let Some(done) = self.boundary_done
                    {
                        done.store(true, Ordering::Release);
                    }
                }
            }
            rayon::scope(|scope| {
                for i in 0..num_workers {
                    let worker = &worker;
                    let remaining_ref = &wave1_remaining;
                    let eip7702_claimed_ref = &eip7702_claimed;
                    let helper_ref = eip7702_helper.as_ref();
                    let stopped_ref = &stopped;
                    scope.spawn(move |_| {
                        {
                            let _active_guard = DecrSignalOnDrop {
                                remaining: remaining_ref,
                                boundary_done: wave1_boundary_done,
                            };
                            if let Err(payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(i)))
                            {
                                dispose_panic_payload(payload);
                            }
                        }
                        // Only once this lane has finished all Wave-1 work, all prelaunch tasks
                        // have finished, and at least one other Wave-1 worker is still running may
                        // a single idle lane run the cancellable EIP-7702 authorization helper.
                        // Keep all helper eligibility calls (including `crypto` trait methods)
                        // inside the worker `catch_unwind` boundary.
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let helper_stop =
                                    || stopped_ref() || remaining_ref.load(Ordering::Acquire) == 0;
                                if let Some(helper) = helper_ref
                                    && remaining_ref.load(Ordering::Acquire) > 0
                                    && helper
                                        .prelaunch_remaining
                                        .is_none_or(|p| p.load(Ordering::Acquire) == 0)
                                    && !helper_stop()
                                    && helper.fork >= Fork::Prague
                                    && crypto.uses_global_recovery_cache()
                                    && eip7702_claimed_ref
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::AcqRel,
                                            Ordering::Relaxed,
                                        )
                                        .is_ok()
                                {
                                    warm_eip7702_authorizations(
                                        helper.txs,
                                        helper.chain_id,
                                        helper.fork,
                                        crypto,
                                        helper.budget,
                                        EIP7702_BACKGROUND_WARM_MIN_LIST_LEN,
                                        &helper_stop,
                                    );
                                }
                            }))
                        {
                            dispose_panic_payload(payload);
                        }
                    });
                }
            });
            // Flush any partial coalesced speculative trie-warm batch immediately as Wave-1
            // completes (before joining Tier-3 read-ahead or Wave-2 workers).
            if let Some(writes) = writes {
                writes.on_event(WarmWritesEvent::Flush);
            }
            // Release the global Rayon pool immediately for the concurrent merkleizer.
            if let Some(done) = wave1_done {
                done.store(true, Ordering::Release);
            }
            if let Some(done) = wave1_boundary_done {
                done.store(true, Ordering::Release);
            }
        };
        // Only emit speculative trie-path writes from Wave-2 on high-core hosts (`>= 24` fast CPUs)
        // that have spare cores and I/O headroom alongside active merkleization; on `<= 16`-CPU
        // cold-store hosts (`cold-s6`), Wave-1 already warmed the block's speculative write paths
        // before `wave1_done`, and late sub-threshold Wave-2 flushes compete directly with the
        // cold merkleizer for NVMe IOPS and CPU.
        let wave2_writes = writes.filter(|_| warm_store_trie_prefetch_enabled(fast_cpus));
        let wave2_trie_budget = AtomicUsize::new(WAVE2_MAX_TRIE_EXTRACTIONS);
        let run_wave2_lane = |results: &WarmedTxs, lane: usize, wave2_workers: usize| {
            let store = store.clone();
            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
            let mut memory_pool = Vec::with_capacity(1);
            let mut initcode_pool = Vec::new();
            let mut substate_pool: Option<Substate> = None;
            // Flush any partial Wave-2 trie-warm batch on lane exit (including execution
            // cancellation while merkleization is still draining; `SpeculativeTrieBatch` checks
            // `trie_warm_done` so expired flushes are immediate no-ops).
            struct Wave2FlushOnDrop<'a> {
                writes: Option<&'a dyn WarmWritesSink>,
                emitted: bool,
            }
            impl Drop for Wave2FlushOnDrop<'_> {
                fn drop(&mut self) {
                    if self.emitted
                        && let Some(writes) = self.writes
                        && let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                writes.on_event(WarmWritesEvent::Flush);
                            }))
                    {
                        dispose_panic_payload(payload);
                    }
                }
            }
            let mut wave2_flush = Wave2FlushOnDrop {
                writes: wave2_writes,
                emitted: false,
            };
            loop {
                if stopped() {
                    return;
                }
                let exec_pos = results.executed.load(Ordering::Acquire);
                if exec_pos + 1 >= n_txs {
                    return;
                }
                let cid = results.overlay.commit_id.load(Ordering::Acquire);
                if cid == 0 {
                    results.overlay.wait_for_update(0, &stopped);
                    continue;
                }
                let mut did_work = false;
                // Start 2 positions ahead of Core 0 so Wave-2 never races Core 0
                // on `exec_pos + 1` and induces `take_or_wait` stalls.
                let start_pos = (exec_pos + 2).min(n_txs);
                let end_pos = (start_pos + WAVE2_LOOKAHEAD_WINDOW).min(n_txs);
                let span = end_pos.saturating_sub(start_pos);
                let stride = wave2_workers.min(span).max(1);
                let mut pos = start_pos + (lane % stride);
                while pos < end_pos {
                    if stopped() {
                        return;
                    }
                    if results.executed.load(Ordering::Acquire) + 1 >= pos {
                        pos += stride;
                        continue;
                    }
                    let cur_cid = results.overlay.commit_id.load(Ordering::Acquire);
                    let (tx, tx_sender) = txs_with_sender[pos];
                    if let Some(guard) = results.try_claim_stale(
                        pos,
                        cur_cid,
                        tx_sender,
                        tx.nonce(),
                        store.as_ref(),
                        header.coinbase,
                        MAX_CONFLICT_REWARMS,
                    ) {
                        did_work = true;
                        let overlay_db: Arc<dyn Database> = Arc::new(OverlayDb::new(
                            store.clone(),
                            results.overlay.clone(),
                            cur_cid,
                        ));
                        let mut db = GeneralizedDatabase::new(overlay_db);
                        let coinbase_before = coinbase_balance(&mut db, header.coinbase).ok();
                        db.tx_reads = Some(TxReads::default());
                        let result = Self::run_tx_in_block_with_cancel(
                            tx,
                            tx_sender,
                            header,
                            &mut db,
                            vm_type,
                            base_blob_fee_per_gas,
                            &mut stack_pool,
                            &mut memory_pool,
                            &mut initcode_pool,
                            &mut substate_pool,
                            false,
                            false,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                            Some(&stopped),
                        );
                        let captured = match result {
                            Ok(Ok(report)) => coinbase_before.and_then(|cb| {
                                let tx_hash = results
                                    .tx_cache()
                                    .and_then(|cache| cache.tx_hash_at_bound(pos, crypto))
                                    .unwrap_or_else(|| tx.verified_canonical_hash(crypto));
                                let provenance = CaptureProvenance::new(
                                    tx_hash,
                                    tx_sender,
                                    header.parent_hash,
                                    chain_id,
                                    &evm_config,
                                    verified_header_hash,
                                );
                                WarmedTx::capture_with_cancel(
                                    &mut db,
                                    report,
                                    tx_sender,
                                    header.coinbase,
                                    cb,
                                    true,
                                    Some(&parent_store),
                                    None,
                                    provenance,
                                    crypto,
                                    &stopped,
                                )
                            }),
                            _ => None,
                        };
                        let captured_ok = captured.is_some();
                        db.tx_reads = None;
                        // Publish the completed result immediately so Core 0 never waits behind
                        // speculative trie-write extraction or batch-sink locking.
                        guard.finish(captured);
                        // Feed bounded Wave-2 dirty writes into the shared coalescing batch on
                        // high-core hosts (without forcing sub-threshold flushes on every
                        // lookahead pass).
                        if captured_ok
                            && let Some(writes) = wave2_writes
                            && !stopped()
                        {
                            let (rem_slots, rem_accounts) = writes.remaining_budget();
                            if (rem_slots > 0 || rem_accounts > 0)
                                && try_claim_budget(&wave2_trie_budget)
                            {
                                let mut visited = 0usize;
                                if stream_speculative_writes_to_sink(
                                    &db,
                                    writes,
                                    &mut visited,
                                    &stopped,
                                ) {
                                    wave2_flush.emitted = true;
                                }
                            }
                        }
                    }
                    pos += stride;
                }
                if !did_work {
                    if wave2_flush.emitted
                        && let Some(writes) = wave2_writes
                        && !stopped()
                    {
                        writes.on_event(WarmWritesEvent::Flush);
                        wave2_flush.emitted = false;
                    }
                    results.overlay.wait_for_update(cid, &stopped);
                }
            }
        };
        let mut run_waves = || {
            let wave2_lease = concurrent_wave2_lease.take();
            if let Some(results) = results
                && n_txs > 4
                && !stopped()
            {
                if concurrent_wave2 {
                    if let Some((pool, _lease)) = wave2_lease {
                        let wave2_workers = pool.current_num_threads();
                        // Run Wave-1 on the calling thread (`block_executor_warmer`) while
                        // Wave-2 lanes run on `wave2_rewarm_pool`, avoiding a per-block
                        // `warm-wave2-coord` OS thread spawn and containing panics before they
                        // reach Rayon's scope latch.
                        run_in_place_scope_contained(
                            pool,
                            wave2_workers,
                            |lane| run_wave2_lane(results, lane, wave2_workers),
                            run_wave1,
                            || {
                                local_abort.store(true, Ordering::Release);
                                results.overlay.wake_waiters();
                            },
                        );
                    } else {
                        run_wave1();
                    }
                } else {
                    drop(wave2_lease);
                    run_wave1();
                    if !stopped() {
                        if wave2_pool_threads(fast_cpus) <= 1
                            && rayon::current_thread_index().is_none()
                        {
                            // Low-core hosts (`<= 7` fast CPUs) run the single sequential Wave-2
                            // lane inline on `block_executor_warmer`, avoiding spawning an extra
                            // persistent `warm-rewarm-0` Rayon thread. Acquire the shared Wave-2
                            // lease so concurrent imports cannot run multiple inline scanners or
                            // overlap with a pooled fallback, and never run inline on a Rayon
                            // worker thread so `wait_for_update` cannot park a global Rayon worker.
                            if let Some(lease) = try_acquire_wave2_lease(&WAVE2_REWARM_POOL_LEASE) {
                                if let Err(payload) =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        run_wave2_lane(results, 0, 1)
                                    }))
                                {
                                    dispose_panic_payload(payload);
                                }
                                drop(lease);
                            }
                        } else if let Some((pool, _lease)) = try_acquire_wave2_rewarm_pool() {
                            let wave2_workers = pool.current_num_threads();
                            run_in_place_scope_contained(
                                pool,
                                wave2_workers,
                                |lane| run_wave2_lane(results, lane, wave2_workers),
                                || (),
                                || {
                                    local_abort.store(true, Ordering::Release);
                                    results.overlay.wake_waiters();
                                },
                            );
                        }
                    }
                }
            } else {
                drop(wave2_lease);
                run_wave1();
            }
        };
        // Dedicated 2-thread read-ahead server: wakes immediately (`< 5 µs`) on Core-0 or Wave-1
        // posts regardless of what Wave-1/Wave-2 are doing, and exits promptly once execution
        // finishes. Guarded by `ReadAheadPoolLease` so concurrent block imports never stall.
        let serve_read_aheads = |results: &WarmedTxs| {
            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
            let mut memory_pool = Vec::with_capacity(1);
            let mut initcode_pool = Vec::new();
            let mut substate_pool: Option<Substate> = None;
            let read_ahead_state = &results.read_ahead;
            loop {
                if stopped() {
                    return;
                }
                let Some((position, wave1_guard)) = read_ahead_state.take_posted() else {
                    read_ahead_state.wait_for_post(&stopped);
                    continue;
                };
                let is_wave1 = wave1_guard.is_some();
                if is_wave1 && !results.is_in_flight(position) {
                    // Warmer finished this tx before pickup: refund Wave-1's trigger token.
                    read_ahead_state
                        .wave1_triggers_left
                        .fetch_add(1, Ordering::Relaxed);
                    drop(wave1_guard);
                    continue;
                }
                let reading = std::panic::AssertUnwindSafe(|| {
                    read_ahead(
                        position,
                        is_wave1,
                        &mut stack_pool,
                        &mut memory_pool,
                        &mut initcode_pool,
                        &mut substate_pool,
                    )
                });
                if let Err(payload) = std::panic::catch_unwind(reading) {
                    dispose_panic_payload(payload);
                }
                drop(wave1_guard);
                read_ahead_state.stats.ended.fetch_add(1, Ordering::Release);
            }
        };
        match results.zip(try_acquire_read_ahead_pool()) {
            Some((results, (pool, _lease))) if !stopped() => {
                results.read_ahead.set_gas(header.gas_limit);
                run_in_place_scope_contained(
                    pool,
                    pool.current_num_threads(),
                    |_| serve_read_aheads(results),
                    run_waves,
                    || {
                        local_abort.store(true, Ordering::Release);
                        results.read_ahead.wake_all();
                        results.overlay.wake_waiters();
                    },
                );
            }
            _ => run_waves(),
        }
        Ok(())
    }

    /// Runs warming units in parallel, the transactions of each unit in order. A unit is
    /// either a sender's whole group, whose state carries from one transaction to the next,
    /// or a single transaction split out of a heavy group (see `split_heavy_sender_groups`),
    /// which runs against the parent state with the nonce check off.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn warm_units(
        units: Vec<WarmUnit<'_>>,
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        vm_should_stop: &(dyn Fn() -> bool + Sync),
        captured: Option<&PrewarmedTxMap>,
        max_workers: Option<usize>,
        writes: Option<&dyn WarmWritesSink>,
    ) -> Result<(), EvmError> {
        if units.is_empty() {
            return Ok(());
        }
        // Block-invariant EVM config + chain id, computed once and shared (by copy)
        // across the parallel warming workers.
        let chain_config = store.get_chain_config()?;
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
        let chain_id = chain_config.chain_id;
        // Block-invariant base blob fee, computed once and shared across workers.
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;
        let captured = captured.filter(|_| crypto.is_native_crypto());
        let prewarm_env = (evm_config.fork < Fork::Amsterdam && matches!(vm_type, VMType::L1))
            .then(|| PrewarmHeaderEnv::from_header(header, base_blob_fee_per_gas));

        let next = AtomicUsize::new(0);
        let rayon_threads = rayon::current_num_threads();
        // When `max_workers` is set (inter-slot mempool prewarmer), reserve at least one global
        // Rayon worker for incoming block imports so an in-flight synchronous store read cannot
        // occupy the entire global pool; if only <= 1 prewarm worker fits, run inline on the
        // calling coordinator thread (`mempool_prewarmer`) without touching global Rayon.
        let num_workers = match max_workers {
            Some(limit) => limit.min(rayon_threads.saturating_sub(1)).min(units.len()),
            None => rayon_threads.min(units.len()).max(1),
        };
        let run_worker = || {
            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
            let mut memory_pool = Vec::with_capacity(1);
            let mut initcode_pool = Vec::new();
            let mut substate_pool: Option<Substate> = None;
            loop {
                if should_stop() {
                    return;
                }
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(unit) = units.get(idx) else {
                    return;
                };
                if let Some(map) = captured
                    && prewarm_env.is_some()
                    && unit.txs.iter().enumerate().all(|(i, tx)| {
                        let hash = unit
                            .tx_hashes
                            .get(i)
                            .copied()
                            .filter(|_| crypto.is_native_crypto())
                            .unwrap_or_else(|| tx.verified_canonical_hash(crypto));
                        map.contains(&hash)
                    })
                {
                    continue;
                }
                // Each unit gets its own db instance for state propagation.
                let mut group_db = GeneralizedDatabase::new(store.clone());
                let mut prev_ok = true;
                let mut any_uncaptured = false;
                let mut unit_visited = 0usize;
                let mut captured_dirty_handles: Vec<std::sync::Weak<PrewarmDirtyKeys>> = Vec::new();
                for (tx_in_unit_idx, &tx) in unit.txs.iter().enumerate() {
                    if should_stop() {
                        return;
                    }
                    if let (Some(map), Some(env)) = (captured, prewarm_env)
                        && crypto.is_native_crypto()
                        && prev_ok
                        && !unit.split
                        && !matches!(tx, Transaction::FrameTransaction(_))
                    {
                        let coinbase_before = coinbase_balance(&mut group_db, header.coinbase).ok();
                        group_db.tx_reads = Some(TxReads::default());
                        let res = Self::run_tx_in_block_with_cancel(
                            tx,
                            unit.sender,
                            header,
                            &mut group_db,
                            vm_type,
                            base_blob_fee_per_gas,
                            &mut stack_pool,
                            &mut memory_pool,
                            &mut initcode_pool,
                            &mut substate_pool,
                            false,
                            false,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                            Some(vm_should_stop),
                        );
                        match res {
                            Ok(Ok(report)) => {
                                if should_stop() {
                                    group_db.tx_reads = None;
                                    return;
                                }
                                let base_is_parent_store = tx_in_unit_idx == 0;
                                let tx_hash = unit
                                    .tx_hashes
                                    .get(tx_in_unit_idx)
                                    .copied()
                                    .filter(|_| crypto.is_native_crypto())
                                    .unwrap_or_else(|| tx.verified_canonical_hash(crypto));
                                let provenance = CaptureProvenance::new(
                                    tx_hash,
                                    unit.sender,
                                    header.parent_hash,
                                    chain_id,
                                    &evm_config,
                                    None,
                                );
                                if let Some(warmed) = coinbase_before.and_then(|cb| {
                                    WarmedTx::capture_with_cancel(
                                        &mut group_db,
                                        report,
                                        unit.sender,
                                        header.coinbase,
                                        cb,
                                        base_is_parent_store,
                                        None,
                                        Some(env),
                                        provenance,
                                        crypto,
                                        should_stop,
                                    )
                                }) {
                                    if should_stop() {
                                        group_db.tx_reads = None;
                                        return;
                                    }
                                    // Stream each captured transaction's individual dirty keys
                                    // directly into the sink so duplicates discarded by the sink
                                    // never waste remaining capacity, while a later tx restoring a
                                    // slot cannot omit an earlier capture's trie paths.
                                    if let Some(writes) = writes
                                        && !should_stop()
                                        && unit_visited < MAX_SPECULATIVE_WRITE_VISITS
                                    {
                                        warmed.stream_dirty_trie_keys_to_sink(
                                            writes,
                                            &mut unit_visited,
                                            should_stop,
                                        );
                                    }
                                    if should_stop() {
                                        group_db.tx_reads = None;
                                        return;
                                    }
                                    if let Some(handle) = map.insert_returning_dirty(
                                        tx_hash,
                                        warmed,
                                        writes.is_some(),
                                    ) {
                                        captured_dirty_handles.push(handle);
                                    }
                                } else {
                                    any_uncaptured = true;
                                }
                                group_db.tx_reads = None;
                                continue;
                            }
                            Ok(Err(VMError::TxValidation(err)))
                                if matches!(
                                    err.as_ref(),
                                    TxValidationError::InsufficientAccountFunds
                                ) =>
                            {
                                group_db.tx_reads = None;
                                prev_ok = false;
                            }
                            _ => {
                                group_db.tx_reads = None;
                                prev_ok = false;
                                any_uncaptured = true;
                                continue;
                            }
                        }
                    }
                    any_uncaptured = true;
                    let _ = Self::run_tx_in_block_with_cancel(
                        tx,
                        unit.sender,
                        header,
                        &mut group_db,
                        vm_type,
                        base_blob_fee_per_gas,
                        &mut stack_pool,
                        &mut memory_pool,
                        &mut initcode_pool,
                        &mut substate_pool,
                        true,
                        unit.split,
                        crypto,
                        evm_config,
                        chain_id,
                        // Warming discards results; the EXECUTE precompile is not run
                        // here (the real execution path carries the validator).
                        None,
                        Some(vm_should_stop),
                    );
                }
                if let Some(writes) = writes
                    && !should_stop()
                {
                    if !captured_dirty_handles.is_empty() {
                        writes.on_event(WarmWritesEvent::CapturedDirty(captured_dirty_handles));
                    }
                    if any_uncaptured && unit_visited < MAX_SPECULATIVE_WRITE_VISITS {
                        stream_speculative_writes_to_sink(
                            &group_db,
                            writes,
                            &mut unit_visited,
                            should_stop,
                        );
                    }
                }
            }
        };
        if num_workers <= 1 {
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_worker))
            {
                dispose_panic_payload(payload);
            }
        } else {
            rayon::scope(|scope| {
                for _ in 0..num_workers {
                    scope.spawn(|_| {
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(&run_worker))
                        {
                            dispose_panic_payload(payload);
                        }
                    });
                }
            });
        }
        Ok(())
    }

    /// Flattened (address, slot) storage worklist for a BAL, in natural account
    /// order (slots grouped per account for storage-trie locality).
    #[cfg(feature = "rayon")]
    pub fn bal_storage_slots(bal: &BlockAccessList) -> Vec<(Address, H256)> {
        bal.accounts()
            .iter()
            .flat_map(|ac| {
                ac.all_storage_slots()
                    .map(move |slot| (ac.address, H256::from_uint(&slot)))
            })
            .collect()
    }

    /// Concurrent block warmer for the BAL path: prefetches account states and
    /// contract code while execution runs.
    ///
    /// Storage slots are deliberately NOT warmed here. They are prefetched
    /// synchronously before the executor starts (see `bal_storage_slots` and the
    /// call site in `blockchain.rs`); warming them concurrently here let the
    /// executor race the warmer to the trie for SSTORE original values and cost
    /// ~22% of CPU. Keep storage warming synchronous and up front.
    #[cfg(feature = "rayon")]
    pub fn warm_block_from_bal(
        bal: &BlockAccessList,
        store: Arc<dyn Database>,
        cancelled: &AtomicBool,
    ) -> Result<(), EvmError> {
        let accounts = bal.accounts();
        if accounts.is_empty() {
            return Ok(());
        }

        // Warm the accounts in chunks, in parallel, each chunk's states and then its
        // code, so that whatever is warmed first is usable by the executor right away.
        // Fetching every state as one batch before any code published nothing until
        // the whole batch was read: on a block whose transactions walk thousands of
        // distinct contracts, the executor cold-loaded each one itself while the
        // warmer read the same data in the background, and both finished together.
        // Storage slots are prefetched synchronously before the executor starts (see
        // `bal_storage_slots` at the call site), so only states and code are left here.
        let warm_chunk = |chunk: &[AccountChanges]| -> Result<(), EvmError> {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            let addresses: Vec<Address> = chunk.iter().map(|ac| ac.address).collect();
            let (code_hashes, _) = store
                .prefetch_accounts_batched(&addresses, false)
                .map_err(|e| EvmError::Custom(format!("prefetch_accounts_batched: {e}")))?;
            if !cancelled.load(Ordering::Relaxed) && !code_hashes.is_empty() {
                let _ = store.prefetch_codes(&code_hashes);
            }
            Ok(())
        };

        // A short list is read on this thread: waking dozens of pool threads costs
        // more than the handful of reads, and on a short block that wake-up shows.
        if accounts.len() <= BAL_WARM_INLINE_ACCOUNTS {
            return accounts
                .chunks(BAL_WARM_CHUNK_ACCOUNTS)
                .try_for_each(warm_chunk);
        }
        let Some(pool) = bal_warm_pool() else {
            return accounts
                .chunks(BAL_WARM_CHUNK_ACCOUNTS)
                .try_for_each(warm_chunk);
        };
        pool.install(|| {
            accounts
                .par_chunks(BAL_WARM_CHUNK_ACCOUNTS)
                .try_for_each(|chunk| {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        warm_chunk(chunk)
                    })) {
                        Ok(res) => res,
                        Err(payload) => {
                            dispose_panic_payload(payload);
                            Err(EvmError::Custom("BAL warm chunk panicked".to_string()))
                        }
                    }
                })
        })
    }

    fn send_state_transitions_tx(
        merkleizer: &Sender<Vec<AccountUpdate>>,
        db: &mut GeneralizedDatabase,
        queue_length: &AtomicUsize,
    ) -> Result<(), EvmError> {
        let transitions = LEVM::get_state_transitions_tx(db)?;
        db.store.record_block_writes(&transitions);
        // Increment before sending so the merkleizer consumer can never observe the message
        // and `fetch_sub(1)` before the producer increments `queue_length`.
        queue_length.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = merkleizer.send(transitions) {
            queue_length.fetch_sub(1, Ordering::Relaxed);
            return Err(EvmError::Custom(format!("send failed: {e}")));
        }
        Ok(())
    }

    fn setup_env(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &GeneralizedDatabase,
        vm_type: VMType,
    ) -> Result<Environment, VMError> {
        // `chain_config` (a dyn-dispatch copy) and `EVMConfig`/fork/blob-schedule are
        // block-invariant; in a block loop, compute them once and use
        // `setup_env_with_config` instead. This single-tx entry point computes them here.
        let chain_config = db.store.get_chain_config()?;
        let config = EVMConfig::new_from_chain_config(&chain_config, block_header);
        let base_blob_fee_per_gas =
            get_base_fee_per_blob_gas(block_header.excess_blob_gas, &config)?;
        Self::setup_env_with_config(
            tx,
            tx_sender,
            block_header,
            config,
            chain_config.chain_id,
            vm_type,
            base_blob_fee_per_gas,
        )
    }

    /// Per-tx `Environment` builder that takes the block-invariant `EVMConfig` and
    /// `chain_id` precomputed once per block, avoiding a per-tx `get_chain_config()`
    /// dyn-dispatch `ChainConfig` copy + `fork`/blob-schedule recompute.
    fn setup_env_with_config(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        config: EVMConfig,
        chain_id: u64,
        vm_type: VMType,
        base_blob_fee_per_gas: U256,
    ) -> Result<Environment, VMError> {
        let gas_price: U256 = calculate_gas_price_for_tx(
            tx,
            block_header.base_fee_per_gas.unwrap_or_default(),
            &vm_type,
        )?;

        let block_excess_blob_gas = block_header.excess_blob_gas;
        let env = Environment {
            origin: tx_sender,
            gas_limit: tx.gas_limit(),
            config,
            block_number: block_header.number,
            coinbase: block_header.coinbase,
            timestamp: block_header.timestamp,
            prev_randao: Some(block_header.prev_randao),
            slot_number: block_header
                .slot_number
                .map(U256::from)
                .unwrap_or(U256::zero()),
            chain_id: chain_id.into(),
            base_fee_per_gas: block_header.base_fee_per_gas.unwrap_or_default().into(),
            base_blob_fee_per_gas,
            gas_price,
            block_excess_blob_gas,
            block_blob_gas_used: block_header.blob_gas_used,
            tx_blob_hashes: tx.blob_versioned_hashes(),
            tx_max_priority_fee_per_gas: tx.max_priority_fee().map(U256::from),
            tx_max_fee_per_gas: tx.max_fee_per_gas().map(U256::from),
            tx_max_fee_per_blob_gas: tx.max_fee_per_blob_gas(),
            tx_nonce: tx.nonce(),
            block_gas_limit: block_header.gas_limit,
            difficulty: block_header.difficulty,
            is_privileged: matches!(tx, Transaction::PrivilegedL2Transaction(_)),
            fee_token: tx.fee_token(),
            disable_balance_check: false,
            disable_nonce_check: false,
            trace_eth_transfers: false,
            disable_gas_allowance_check: false,
            disable_sender_eoa_check: false,
            disable_execution_gas_cap: false,
            is_system_call: false,
        };

        Ok(env)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_tx(
        // The transaction to execute.
        tx: &Transaction,
        // The transaction's recovered address
        tx_sender: Address,
        // The block header for the current block.
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        stateless_validator: Option<&dyn StatelessValidator>,
    ) -> Result<ExecutionReport, EvmError> {
        Self::execute_tx_with_cancel(
            tx,
            tx_sender,
            block_header,
            db,
            vm_type,
            crypto,
            stateless_validator,
            None,
        )
    }

    /// Like [`LEVM::execute_tx`] with an optional cooperative cancellation callback checked at
    /// EVM jump points (`JUMP`/`JUMPI`), used by cancellable payload builders so an evicted or
    /// superseded build exits promptly even during a long-running transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_tx_with_cancel(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        stateless_validator: Option<&dyn StatelessValidator>,
        cancel_check: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<ExecutionReport, EvmError> {
        let env = Self::setup_env(tx, tx_sender, block_header, db, vm_type)?;
        let mut vm = VM::new(
            env,
            db,
            tx,
            LevmCallTracer::disabled(),
            vm_type,
            crypto,
            stateless_validator,
        )?;
        vm.cancel_check = cancel_check;

        vm.execute().map_err(VMError::into)
    }

    /// Like [`LEVM::execute_tx`] but for `eth_simulateV1`: validation failures
    /// come back as structured [`SimulationTxError::Validation`] (the caller
    /// maps each variant to its spec error code and aborts the request), and
    /// the simulation relaxations are applied to the environment.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_tx_for_simulation(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        validate: bool,
        trace_eth_transfers: bool,
    ) -> Result<ExecutionReport, SimulationTxError> {
        Self::execute_tx_for_simulation_with_cancel(
            tx,
            tx_sender,
            block_header,
            db,
            vm_type,
            crypto,
            validate,
            trace_eth_transfers,
            None,
        )
    }

    /// [`LEVM::execute_tx_for_simulation`] that stops once `cancel_check` returns true. The
    /// check runs at the interpreter's existing cancellation points (`JUMP`/`JUMPI`), the
    /// ones the speculative warmers use, so a looping transaction cannot outlive its request;
    /// the stop comes back as an EVM error. `None` runs exactly like
    /// [`LEVM::execute_tx_for_simulation`].
    #[allow(clippy::too_many_arguments)]
    pub fn execute_tx_for_simulation_with_cancel(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        validate: bool,
        trace_eth_transfers: bool,
        cancel_check: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<ExecutionReport, SimulationTxError> {
        let mut env = Self::setup_env(tx, tx_sender, block_header, db, vm_type)?;
        // The sender-is-EOA check is always skipped in eth_simulateV1; nonce
        // enforcement only applies with `validation: true`.
        env.disable_sender_eoa_check = true;
        env.disable_nonce_check = !validate;
        // Without `validation` a call may spend its whole gas limit on execution after
        // Amsterdam, as `eth_call` may; with it, the EIP-8037 cap holds as for a real
        // transaction. geth: `if !sim.validate { msg.SkipExecutionGasCapCheck() }`.
        env.disable_execution_gas_cap = !validate;
        env.trace_eth_transfers = trace_eth_transfers;
        if !validate {
            adjust_disabled_base_fee(&mut env);
        }
        // With `validation: false` blob fees are zeroed unless the call prices
        // them explicitly (mirrors `adjust_disabled_base_fee`'s blob branch).
        if !validate && tx.max_fee_per_blob_gas().unwrap_or_default().is_zero() {
            env.base_blob_fee_per_gas = U256::zero();
            env.block_excess_blob_gas = None;
        }
        // No stateless validator: simulation answers a query and produces no
        // EIP-8025 execution proof, matching every other simulation and tracing path.
        let mut vm = VM::new(
            env,
            db,
            tx,
            LevmCallTracer::disabled(),
            vm_type,
            crypto,
            None,
        )?;
        vm.validate_base_fee = validate;
        vm.cancel_check = cancel_check;

        vm.execute().map_err(SimulationTxError::from)
    }

    // Like execute_tx but reuses the caller's pools of stacks, memory and initcode buffers,
    // which the block executors keep across their txs. Takes the block-invariant
    // `config`/`chain_id` precomputed once per block (see `setup_env_with_config`).
    #[allow(clippy::too_many_arguments)]
    fn execute_tx_in_block(
        // The transaction to execute.
        tx: &Transaction,
        // The transaction's recovered address
        tx_sender: Address,
        // The block header for the current block.
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        base_blob_fee_per_gas: U256,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
        substate_pool: &mut Option<Substate>,
        disable_balance_check: bool,
        // Only warming sets this, for a transaction run out of order against the parent state.
        disable_nonce_check: bool,
        crypto: &dyn Crypto,
        config: EVMConfig,
        chain_id: u64,
        stateless_validator: Option<&dyn StatelessValidator>,
    ) -> Result<ExecutionReport, EvmError> {
        Self::run_tx_in_block(
            tx,
            tx_sender,
            block_header,
            db,
            vm_type,
            base_blob_fee_per_gas,
            stack_pool,
            memory_pool,
            initcode_pool,
            substate_pool,
            disable_balance_check,
            disable_nonce_check,
            crypto,
            config,
            chain_id,
            stateless_validator,
        )?
        .map_err(VMError::into)
    }

    /// [`Self::execute_tx_in_block`], with the VM's error kept apart from the errors of setting
    /// it up.
    #[allow(clippy::too_many_arguments)]
    fn run_tx_in_block(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        base_blob_fee_per_gas: U256,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
        substate_pool: &mut Option<Substate>,
        disable_balance_check: bool,
        disable_nonce_check: bool,
        crypto: &dyn Crypto,
        config: EVMConfig,
        chain_id: u64,
        stateless_validator: Option<&dyn StatelessValidator>,
    ) -> Result<Result<ExecutionReport, VMError>, EvmError> {
        Self::run_tx_in_block_with_cancel(
            tx,
            tx_sender,
            block_header,
            db,
            vm_type,
            base_blob_fee_per_gas,
            stack_pool,
            memory_pool,
            initcode_pool,
            substate_pool,
            disable_balance_check,
            disable_nonce_check,
            crypto,
            config,
            chain_id,
            stateless_validator,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tx_in_block_with_cancel(
        tx: &Transaction,
        tx_sender: Address,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        base_blob_fee_per_gas: U256,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
        substate_pool: &mut Option<Substate>,
        disable_balance_check: bool,
        disable_nonce_check: bool,
        crypto: &dyn Crypto,
        config: EVMConfig,
        chain_id: u64,
        stateless_validator: Option<&dyn StatelessValidator>,
        cancel_check: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<Result<ExecutionReport, VMError>, EvmError> {
        let mut env = Self::setup_env_with_config(
            tx,
            tx_sender,
            block_header,
            config,
            chain_id,
            vm_type,
            base_blob_fee_per_gas,
        )?;
        env.disable_balance_check = disable_balance_check;
        env.disable_nonce_check = disable_nonce_check;
        // Draw the root frame's stack, memory, and substate buffers from the shared pools (and
        // adopt the stacks and initcode buffers for sub-frames), then return them afterwards so
        // the next tx reuses them instead of allocating per transaction.
        let mut vm = VM::new_pooled_with_substate(
            env,
            db,
            tx,
            LevmCallTracer::disabled(),
            vm_type,
            crypto,
            stateless_validator,
            stack_pool,
            memory_pool,
            initcode_pool,
            Some(substate_pool),
        )?;
        vm.cancel_check = cancel_check;
        vm.speculative = cancel_check.is_some();
        let result = vm.execute();
        // Runs on both success and error paths (execute borrowed `vm` mutably but left it intact).
        vm.reclaim_into_with_substate(stack_pool, memory_pool, initcode_pool, Some(substate_pool));
        Ok(result)
    }

    pub fn undo_last_tx(db: &mut GeneralizedDatabase) -> Result<(), EvmError> {
        db.undo_last_transaction()?;
        Ok(())
    }

    pub fn simulate_tx_from_generic(
        // The transaction to execute.
        tx: &GenericTransaction,
        // The block header for the current block.
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        stateless_validator: Option<&dyn StatelessValidator>,
        execution_gas_cap: ExecutionGasCap,
    ) -> Result<ExecutionResult, EvmError> {
        // `env_from_generic` already relaxes the admission-only validations for every
        // simulation RPC, the gas allowance included. `block_gas_limit` keeps the block's
        // real value there: the GASLIMIT opcode reads it, so overwriting it would make
        // 0x45 return a number that appears nowhere on chain.
        let mut env = env_from_generic(tx, block_header, db, vm_type)?;
        env.disable_execution_gas_cap = execution_gas_cap == ExecutionGasCap::Lifted;

        adjust_disabled_base_fee(&mut env);

        let converted_tx = generic_tx_to_transaction(tx)?;
        let mut vm = vm_from_generic(&converted_tx, env, db, vm_type, crypto, stateless_validator)?;

        vm.execute()
            .map(|value| value.into())
            .map_err(VMError::into)
    }

    /// EIP-8141 mempool validation-prefix simulation (local peer policy, never
    /// consensus). Builds a VM like [`LEVM::execute_tx`] over a fresh
    /// simulation database, activates the [`ValidationObserver`] for the
    /// transaction's sender, runs ONLY the validation-prefix frames, and applies
    /// the admission assertions:
    ///   - no prefix frame reverted;
    ///   - each verify/pay frame that must APPROVE did (the prefix established a
    ///     payer);
    ///   - the deploy frame (if any) left non-empty code at the sender;
    ///   - total simulated prefix gas <= MAX_VERIFY_GAS;
    ///   - no validation-trace rule was violated.
    ///
    /// `canonical_paymaster_code_hash` is the pinned canonical paymaster code
    /// hash, when known (always `None` today, OQ1).
    #[allow(clippy::too_many_arguments)]
    pub fn simulate_frame_validation_prefix(
        tx: &Transaction,
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
        prefix: &ethrex_common::types::ValidationPrefix,
        _canonical_paymaster_code_hash: Option<H256>,
    ) -> Result<FrameValidationOutcome, EvmError> {
        use ethrex_common::types::FRAME_TX_MAX_VERIFY_GAS;

        let frame_tx = match tx {
            Transaction::FrameTransaction(ft) => ft,
            _ => {
                return Err(EvmError::Custom(
                    "simulate_frame_validation_prefix requires a frame transaction".to_string(),
                ));
            }
        };
        let sender = frame_tx.sender;

        let env = Self::setup_env(tx, sender, block_header, db, vm_type)?;
        let mut vm = VM::new(
            env,
            db,
            tx,
            LevmCallTracer::disabled(),
            vm_type,
            crypto,
            None,
        )?;

        // OQ1: no canonical paymaster is resolvable, so the canonical pay-frame
        // exemption never fires (always `None`).
        let canonical_pay_frame: Option<usize> = None;

        let sim = match vm.run_frame_validation_prefix(
            &prefix.frame_indices,
            prefix.deploy_index,
            canonical_pay_frame,
        ) {
            Ok(sim) => sim,
            Err(err) => {
                // A preamble / VM error means the prefix cannot be validated;
                // treat it as a (conservative) rejection rather than failing the
                // whole admission pipeline.
                return Ok(FrameValidationOutcome {
                    passed: false,
                    violation: Some(EvmError::from(err).to_string()),
                    reservation_ceiling: Self::frame_tx_reservation_ceiling(frame_tx),
                    accessed_paymaster: None,
                    touched_sender_slots: Vec::new(),
                });
            }
        };

        let reservation_ceiling = Self::frame_tx_reservation_ceiling(frame_tx);
        let touched_sender_slots = vm.validation_observer.touched_sender_slots.clone();
        // The payer established by the prefix is the paymaster (OQ2: the
        // APPROVE-payment address is treated uniformly as "paymaster", including
        // the self-funded sender). Its canonical flag is always false (OQ1: no
        // canonical paymaster bytecode is resolvable), which is also why
        // `_canonical_paymaster_code_hash` is unused. The observer carries no
        // distinct paymaster, so derive it from the established payer.
        let accessed_paymaster = sim.payer_address.map(|payer| (payer, false));

        // Assertion: a recorded trace violation fails validation.
        if let Some(violation) = &vm.validation_observer.violation {
            return Ok(FrameValidationOutcome {
                passed: false,
                violation: Some(format!("{violation:?}")),
                reservation_ceiling,
                accessed_paymaster,
                touched_sender_slots,
            });
        }

        // Assertion: no prefix frame reverted.
        if sim.any_revert {
            return Ok(FrameValidationOutcome {
                passed: false,
                violation: Some("validation prefix frame reverted".to_string()),
                reservation_ceiling,
                accessed_paymaster,
                touched_sender_slots,
            });
        }

        // Assertion: the prefix established a payer (verify/pay frames must
        // APPROVE-payment; otherwise the transaction has no payer).
        if sim.payer_address.is_none() {
            return Ok(FrameValidationOutcome {
                passed: false,
                violation: Some("validation prefix did not establish a payer".to_string()),
                reservation_ceiling,
                accessed_paymaster,
                touched_sender_slots,
            });
        }

        // Assertion: a deploy frame must leave non-empty code at the sender.
        if prefix.deploy_index.is_some() {
            let code = vm.db.get_account_code(sender).map_err(VMError::from)?;
            if code.is_empty() {
                return Ok(FrameValidationOutcome {
                    passed: false,
                    violation: Some(format!("{:?}", FrameSimViolation::DeployInstalledNoCode)),
                    reservation_ceiling,
                    accessed_paymaster,
                    touched_sender_slots,
                });
            }
        }

        // Assertion: total simulated prefix gas within the verify-gas budget.
        if sim.total_gas_used > FRAME_TX_MAX_VERIFY_GAS {
            return Ok(FrameValidationOutcome {
                passed: false,
                violation: Some(format!(
                    "validation prefix gas {} exceeds MAX_VERIFY_GAS {}",
                    sim.total_gas_used, FRAME_TX_MAX_VERIFY_GAS
                )),
                reservation_ceiling,
                accessed_paymaster,
                touched_sender_slots,
            });
        }

        Ok(FrameValidationOutcome {
            passed: true,
            violation: None,
            reservation_ceiling,
            accessed_paymaster,
            touched_sender_slots,
        })
    }

    /// Mempool reservation ceiling for a frame transaction:
    /// `max_gas * max_fee_per_gas + len(blob_hashes) * 131072 * max_fee_per_blob_gas`,
    /// saturating.
    ///
    /// The consensus `max_cost` that APPROVE collects prices blobs at the
    /// including block's `blob_base_fee` (EIP-8141 §Gas Accounting, TXPARAM 0x06;
    /// `load_tx_param` 0x06 in `opcode_handlers/frame_tx.rs`). That rate is not
    /// known at admission — the simulation runs against the current head, while
    /// execution charges the base fee of whichever later block includes the
    /// transaction — and the blob base fee moves per block, so pricing the
    /// reservation at the head's rate could reserve less than the eventual charge.
    /// `max_fee_per_blob_gas >= blob_base_fee` is an inclusion condition
    /// (EIP-8141 §Blob handling), so the declared max rate bounds every block that
    /// can include the transaction and keeps this a true ceiling.
    ///
    /// Intentionally saturating (not checked): the TXPARAM 0x06 consensus handler
    /// uses checked_mul/checked_add and halts on overflow. Saturating to
    /// `U256::MAX` here only makes the reservation larger, never smaller.
    fn frame_tx_reservation_ceiling(frame_tx: &ethrex_common::types::FrameTransaction) -> U256 {
        let gas_cost =
            U256::from(frame_tx.max_fee_per_gas).saturating_mul(U256::from(frame_tx.max_gas()));
        let blob_cost = U256::from(frame_tx.blob_versioned_hashes.len())
            .saturating_mul(U256::from(131072u64))
            .saturating_mul(frame_tx.max_fee_per_blob_gas);
        gas_cost.saturating_add(blob_cost)
    }

    pub fn get_state_transitions(
        db: &mut GeneralizedDatabase,
    ) -> Result<Vec<AccountUpdate>, EvmError> {
        Ok(db.get_state_transitions()?)
    }

    pub fn get_state_transitions_tx(
        db: &mut GeneralizedDatabase,
    ) -> Result<Vec<AccountUpdate>, EvmError> {
        Ok(db.get_state_transitions_tx()?)
    }

    pub fn process_withdrawals(
        db: &mut GeneralizedDatabase,
        withdrawals: &[Withdrawal],
    ) -> Result<(), EvmError> {
        // For every withdrawal we increment the target account's balance
        for withdrawal in withdrawals {
            let address = withdrawal.address;
            // A zero withdrawal changes nothing, but the spec still reads its recipient
            // (`create_ether`), so a stateless witness has to carry that account's
            // proof. Reading it here is what makes a witness that leaves the proof out
            // fail, as `validation_state_unchanged_account_read` requires; without the
            // read the block validates against an incomplete witness.
            if withdrawal.amount == 0 {
                db.get_account(address).map_err(|_| {
                    EvmError::DB(format!("Withdrawal account {address} could not be read"))
                })?;
                continue;
            }
            let increment = u128::from(withdrawal.amount) * u128::from(GWEI_TO_WEI);
            let account = db
                .get_account_mut(address)
                .map_err(|_| EvmError::DB(format!("Withdrawal account {address} not found")))?;

            let initial_balance = account.info.balance;
            account.info.balance += increment.into();
            let new_balance = account.info.balance;

            // Record balance change for BAL (EIP-7928)
            if let Some(recorder) = db.bal_recorder_mut() {
                recorder.set_initial_balance(address, initial_balance);
                recorder.record_balance_change(address, new_balance);
            }
        }
        Ok(())
    }

    // SYSTEM CONTRACTS
    pub fn beacon_root_contract_call(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<(), EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "beacon_root_contract_call should not be called for L2 VM".to_string(),
            ));
        }

        let beacon_root = block_header.parent_beacon_block_root.ok_or_else(|| {
            EvmError::Header("parent_beacon_block_root field is missing".to_string())
        })?;

        generic_system_contract_levm(
            block_header,
            Bytes::copy_from_slice(beacon_root.as_bytes()),
            db,
            BEACON_ROOTS_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;
        Ok(())
    }

    pub fn process_block_hash_history(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<(), EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "process_block_hash_history should not be called for L2 VM".to_string(),
            ));
        }

        generic_system_contract_levm(
            block_header,
            Bytes::copy_from_slice(block_header.parent_hash.as_bytes()),
            db,
            HISTORY_STORAGE_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;
        Ok(())
    }

    /// Install the canonical EIP-8141 expiry verifier runtime code at
    /// EXPIRY_VERIFIER on Hegota activation (EIP-8141: "At
    /// activation, clients must install..."). Idempotent: writes only when
    /// the existing code differs, so exactly one account update is produced
    /// (at the first Hegota block) and none afterwards.
    pub fn install_expiry_verifier_code(
        db: &mut GeneralizedDatabase,
        crypto: &dyn Crypto,
    ) -> Result<(), EvmError> {
        // Predeploy convention (matches the genesis predeploys 4788/2935/7002/7251).
        const PREDEPLOY_NONCE: u64 = 1;

        let current = db.get_account_code(EXPIRY_VERIFIER_PREDEPLOY.address)?;
        if current.code() == EXPIRY_VERIFIER_RUNTIME_BYTECODE.as_slice() {
            return Ok(());
        }
        let code = Code::from_bytecode(
            Bytes::from_static(&EXPIRY_VERIFIER_RUNTIME_BYTECODE),
            crypto,
        );
        let code_hash = code.hash;
        // Record BAL code/nonce changes if recording is active, so a BAL
        // reconstructor reproduces the same post-state (it takes nonce from
        // prestate otherwise).
        if let Some(recorder) = db.bal_recorder_mut() {
            recorder.record_code_change(EXPIRY_VERIFIER_PREDEPLOY.address, code.code_bytes());
            recorder.record_nonce_change(EXPIRY_VERIFIER_PREDEPLOY.address, PREDEPLOY_NONCE);
        }
        let acc = db
            .get_account_mut(EXPIRY_VERIFIER_PREDEPLOY.address)
            .map_err(EvmError::from)?;
        acc.info.code_hash = code_hash;
        acc.info.nonce = PREDEPLOY_NONCE;
        db.codes.entry(code_hash).or_insert(code);
        Ok(())
    }

    pub(crate) fn read_withdrawal_requests(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<ExecutionReport, EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "read_withdrawal_requests should not be called for L2 VM".to_string(),
            ));
        }

        let report = generic_system_contract_levm(
            block_header,
            Bytes::new(),
            db,
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;

        match report.result {
            TxResult::Success => Ok(report),
            // EIP-7002 specifies that a failed system call invalidates the entire block.
            TxResult::Revert(vm_error) => Err(EvmError::SystemContractCallFailed(format!(
                "REVERT when reading withdrawal requests with error: {vm_error:?}. According to EIP-7002, the revert of this system call invalidates the block.",
            ))),
        }
    }

    pub(crate) fn dequeue_consolidation_requests(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<ExecutionReport, EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "dequeue_consolidation_requests should not be called for L2 VM".to_string(),
            ));
        }

        let report = generic_system_contract_levm(
            block_header,
            Bytes::new(),
            db,
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;

        match report.result {
            TxResult::Success => Ok(report),
            // EIP-7251 specifies that a failed system call invalidates the entire block.
            TxResult::Revert(vm_error) => Err(EvmError::SystemContractCallFailed(format!(
                "REVERT when dequeuing consolidation requests with error: {vm_error:?}. According to EIP-7251, the revert of this system call invalidates the block.",
            ))),
        }
    }

    pub(crate) fn read_builder_deposit_requests(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<ExecutionReport, EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "read_builder_deposit_requests should not be called for L2 VM".to_string(),
            ));
        }

        let report = generic_system_contract_levm(
            block_header,
            Bytes::new(),
            db,
            BUILDER_DEPOSIT_CONTRACT_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;

        match report.result {
            TxResult::Success => Ok(report),
            // EIP-8282 specifies that a failed system call invalidates the entire block.
            TxResult::Revert(vm_error) => Err(EvmError::SystemContractCallFailed(format!(
                "REVERT when reading builder deposit requests with error: {vm_error:?}. According to EIP-8282, the revert of this system call invalidates the block.",
            ))),
        }
    }

    pub(crate) fn dequeue_builder_exit_requests(
        block_header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<ExecutionReport, EvmError> {
        if let VMType::L2(_) = vm_type {
            return Err(EvmError::InvalidEVM(
                "dequeue_builder_exit_requests should not be called for L2 VM".to_string(),
            ));
        }

        let report = generic_system_contract_levm(
            block_header,
            Bytes::new(),
            db,
            BUILDER_EXIT_CONTRACT_ADDRESS.address,
            SYSTEM_ADDRESS,
            vm_type,
            crypto,
        )?;

        match report.result {
            TxResult::Success => Ok(report),
            // EIP-8282 specifies that a failed system call invalidates the entire block.
            TxResult::Revert(vm_error) => Err(EvmError::SystemContractCallFailed(format!(
                "REVERT when dequeuing builder exit requests with error: {vm_error:?}. According to EIP-8282, the revert of this system call invalidates the block.",
            ))),
        }
    }

    pub fn create_access_list(
        mut tx: GenericTransaction,
        header: &BlockHeader,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<(ExecutionResult, AccessList), VMError> {
        // The result is an EIP-2930 access list, so the request is invalid on a block
        // before Berlin, whatever fields the call sets.
        let berlin_block = db.store.get_chain_config()?.berlin_block;
        if berlin_block.is_some_and(|block| header.number < block) {
            return Err(TxValidationError::Type1TxPreFork.into());
        }
        let mut env = env_from_generic(&tx, header, db, vm_type)?;

        adjust_disabled_base_fee(&mut env);

        let converted_tx = generic_tx_to_transaction(&tx)?;
        let mut vm = vm_from_generic(&converted_tx, env.clone(), db, vm_type, crypto, None)?;

        vm.stateless_execute()?;

        // Execute the tx again, now with the created access list.
        tx.access_list = vm.substate.make_access_list();
        let converted_tx = generic_tx_to_transaction(&tx)?;
        let mut vm = vm_from_generic(&converted_tx, env, db, vm_type, crypto, None)?;

        let report = vm.stateless_execute()?;

        Ok((
            report.into(),
            tx.access_list
                .into_iter()
                .map(|x| (x.address, x.storage_keys))
                .collect(),
        ))
    }

    pub fn prepare_block(
        block: &Block,
        db: &mut GeneralizedDatabase,
        vm_type: VMType,
        crypto: &dyn Crypto,
    ) -> Result<(), EvmError> {
        let chain_config = db.store.get_chain_config()?;
        let block_header = &block.header;
        let fork = chain_config.fork(block_header.timestamp);

        // TODO: I don't like deciding the behavior based on the VMType here.
        if let VMType::L2(_) = vm_type {
            return Ok(());
        }

        // EIP-8141: the expiry verifier predeploy must exist from Hegota
        // activation onward. Idempotent install; also
        // hooked in apply_system_calls for the payload-build path.
        if fork >= Fork::Hegota {
            Self::install_expiry_verifier_code(db, crypto)?;
        }

        if block_header.parent_beacon_block_root.is_some() && fork >= Fork::Cancun {
            Self::beacon_root_contract_call(block_header, db, vm_type, crypto)?;
        }

        if fork >= Fork::Prague {
            //eip 2935: stores parent block hash in system contract
            Self::process_block_hash_history(block_header, db, vm_type, crypto)?;
        }
        Ok(())
    }
}

pub fn generic_system_contract_levm(
    block_header: &BlockHeader,
    calldata: Bytes,
    db: &mut GeneralizedDatabase,
    contract_address: Address,
    system_address: Address,
    vm_type: VMType,
    crypto: &dyn Crypto,
) -> Result<ExecutionReport, EvmError> {
    let chain_config = db.store.get_chain_config()?;
    let config = EVMConfig::new_from_chain_config(&chain_config, block_header);
    let env = Environment {
        origin: system_address,
        // EIPs 2935, 4788, 7002 and 7251 dictate that the system calls have a gas
        // limit of 30 million and they do not use intrinsic gas. EELS
        // (process_unchecked_system_transaction) builds the message with
        // intrinsic_regular_gas=0 and gas=SYSTEM_TRANSACTION_GAS, so the contract
        // gets the full SYS_CALL_GAS_LIMIT. We match that by NOT padding the limit
        // here and by zeroing the intrinsic for system calls in the default hook.
        // (A previous `+ TX_BASE_COST` buffer assumed the flat 21000 Prague
        // intrinsic; EIP-2780 lowered Amsterdam's intrinsic to 15000, so the buffer
        // over-funded the frame by 6000 and let an OOG-by-1 system contract avoid
        // running out of gas.)
        gas_limit: SYS_CALL_GAS_LIMIT,
        block_number: block_header.number,
        coinbase: block_header.coinbase,
        timestamp: block_header.timestamp,
        prev_randao: Some(block_header.prev_randao),
        base_fee_per_gas: U256::zero(),
        gas_price: U256::zero(),
        block_excess_blob_gas: block_header.excess_blob_gas,
        block_blob_gas_used: block_header.blob_gas_used,
        // Use the actual block's gas_limit so EIP-8037 cost_per_state_byte is correct.
        // The gas-allowance check is bypassed via `is_system_call` below; feeding
        // i64::MAX here would make cpsb astronomically large and OOG any SSTORE
        // that charges state gas (e.g. EIP-2935, EIP-4788 new-slot writes).
        block_gas_limit: block_header.gas_limit,
        is_system_call: true,
        config,
        ..Default::default()
    };

    // Invariant: with a zero gas price (and `is_system_call` making the hook
    // skip the sender path entirely) a system call leaves no SYSTEM_ADDRESS
    // state behind — no nonce bump, no balance change, not even a read. If
    // this ever becomes non-zero, the hook's system-call branches must be
    // revisited.
    debug_assert!(
        env.gas_price.is_zero() && env.base_fee_per_gas.is_zero(),
        "system calls must run with a zero gas price"
    );

    // This check is not necessary in practice, since contract deployment has succesfully happened in all relevant testnets and mainnet
    // However, it's necessary to pass some of the Hive tests related to system contract deployment, which is why we have it
    // The error that should be returned for the relevant contracts is indicated in the following:
    // https://github.com/ethereum/EIPs/blob/master/EIPS/eip-7002.md#empty-code-failure
    // https://github.com/ethereum/EIPs/blob/master/EIPS/eip-7251.md#empty-code-failure
    // EIP-8282 applies the same empty-code-failure rule to the builder deposit/exit predeploys.
    // No extra fork guard is needed here: builder predeploy addresses only reach this function via
    // extract_all_requests_levm, which gates them on fork >= Amsterdam, so a Prague/Osaka block
    // never passes a builder address to this check.
    if PRAGUE_SYSTEM_CONTRACTS
        .iter()
        .chain(AMSTERDAM_REQUEST_PREDEPLOYS.iter())
        .any(|contract| contract.address == contract_address)
        && db.get_account_code(contract_address)?.is_empty()
    {
        return Err(EvmError::SystemContractCallFailed(format!(
            "System contract: {contract_address} has no code after deployment"
        )));
    };

    let tx = &Transaction::EIP1559Transaction(EIP1559Transaction {
        to: TxKind::Call(contract_address),
        value: U256::zero(),
        data: calldata,
        ..Default::default()
    });
    // EIP-7928: Mark BAL recorder as in system call mode to filter SYSTEM_ADDRESS changes
    if let Some(recorder) = db.bal_recorder.as_mut() {
        recorder.enter_system_call();
    }

    let result = VM::new(
        env,
        db,
        tx,
        LevmCallTracer::disabled(),
        vm_type,
        crypto,
        None,
    )
    .and_then(|mut vm| vm.execute())
    .map_err(EvmError::from);

    // EIP-7928: Exit system call mode before restoring accounts (must run even on error)
    if let Some(recorder) = db.bal_recorder.as_mut() {
        recorder.exit_system_call();
    }

    result
}

/// System-contract outputs collected during post-tx execution (before receipts-root finish).
struct SystemRequestsData {
    withdrawals_data: Vec<u8>,
    consolidation_data: Vec<u8>,
    amsterdam_builder_data: Option<(Vec<u8>, Vec<u8>)>,
}

/// Runs the DB-mutating Prague/Amsterdam system request calls (`read_withdrawal_requests`,
/// `dequeue_consolidation_requests`, and Amsterdam builder requests) without requiring `&[Receipt]`,
/// allowing the caller to flush the final state transitions to the merkleizer before waiting on
/// streaming receipts-root completion.
fn extract_system_requests_levm(
    db: &mut GeneralizedDatabase,
    header: &BlockHeader,
    vm_type: VMType,
    crypto: &dyn Crypto,
) -> Result<Option<SystemRequestsData>, EvmError> {
    if let VMType::L2(_) = vm_type {
        return Err(EvmError::InvalidEVM(
            "extract_all_requests_levm should not be called for L2 VM".to_string(),
        ));
    }
    let chain_config = db.store.get_chain_config()?;
    let fork = chain_config.fork(header.timestamp);
    if fork < Fork::Prague {
        return Ok(None);
    }
    let withdrawals_data: Vec<u8> = LEVM::read_withdrawal_requests(header, db, vm_type, crypto)?
        .output
        .into();
    let consolidation_data: Vec<u8> =
        LEVM::dequeue_consolidation_requests(header, db, vm_type, crypto)?
            .output
            .into();
    let amsterdam_builder_data = if fork >= Fork::Amsterdam {
        let builder_deposit_data: Vec<u8> =
            LEVM::read_builder_deposit_requests(header, db, vm_type, crypto)?
                .output
                .into();
        let builder_exit_data: Vec<u8> =
            LEVM::dequeue_builder_exit_requests(header, db, vm_type, crypto)?
                .output
                .into();
        Some((builder_deposit_data, builder_exit_data))
    } else {
        None
    };
    Ok(Some(SystemRequestsData {
        withdrawals_data,
        consolidation_data,
        amsterdam_builder_data,
    }))
}

fn finish_all_requests_levm(
    sys: SystemRequestsData,
    receipts: &[Receipt],
    chain_config: &ethrex_common::types::ChainConfig,
) -> Result<Vec<Requests>, EvmError> {
    let deposits = Requests::from_deposit_receipts(chain_config.deposit_contract_address, receipts)
        .ok_or(EvmError::InvalidDepositRequest)?;
    let withdrawals = Requests::from_withdrawals_data(sys.withdrawals_data);
    let consolidation = Requests::from_consolidation_data(sys.consolidation_data);
    let mut requests = Vec::with_capacity(if sys.amsterdam_builder_data.is_some() {
        5
    } else {
        3
    });
    requests.push(deposits);
    requests.push(withdrawals);
    requests.push(consolidation);
    if let Some((builder_deposit_data, builder_exit_data)) = sys.amsterdam_builder_data {
        requests.push(Requests::from_builder_deposit_data(builder_deposit_data));
        requests.push(Requests::from_builder_exit_data(builder_exit_data));
    }
    Ok(requests)
}

#[allow(unreachable_code)]
#[allow(unused_variables)]
pub fn extract_all_requests_levm(
    receipts: &[Receipt],
    db: &mut GeneralizedDatabase,
    header: &BlockHeader,
    vm_type: VMType,
    crypto: &dyn Crypto,
) -> Result<Vec<Requests>, EvmError> {
    let Some(sys) = extract_system_requests_levm(db, header, vm_type, crypto)? else {
        return Ok(Default::default());
    };
    let chain_config = db.store.get_chain_config()?;
    finish_all_requests_levm(sys, receipts, &chain_config)
}

/// Calculating gas_price according to EIP-1559 rules
/// See https://github.com/ethereum/go-ethereum/blob/7ee9a6e89f59cee21b5852f5f6ffa2bcfc05a25f/internal/ethapi/transaction_args.go#L430
pub fn calculate_gas_price_for_generic(tx: &GenericTransaction, basefee: u64) -> U256 {
    if !tx.gas_price.is_zero() {
        // Legacy gas field was specified, use it
        tx.gas_price
    } else {
        // Backfill the legacy gas price for EVM execution, (zero if max_fee_per_gas is zero)
        min(
            tx.max_priority_fee_per_gas.unwrap_or(0) + basefee,
            tx.max_fee_per_gas.unwrap_or(0),
        )
        .into()
    }
}

pub fn calculate_gas_price_for_tx(
    tx: &Transaction,
    mut fee_per_gas: u64,
    vm_type: &VMType,
) -> Result<U256, VMError> {
    let Some(max_priority_fee) = tx.max_priority_fee() else {
        // Legacy transaction
        return Ok(tx.gas_price());
    };

    let max_fee_per_gas = tx
        .max_fee_per_gas()
        .ok_or_else(|| VMError::from(TxValidationError::InsufficientMaxFeePerGas))?;

    if let VMType::L2(fee_config) = vm_type
        && let Some(operator_fee_config) = &fee_config.operator_fee_config
    {
        fee_per_gas += operator_fee_config.operator_fee_per_gas;
    }

    Ok(min(max_priority_fee + fee_per_gas, max_fee_per_gas).into())
}

/// When basefee tracking is disabled  (ie. env.disable_base_fee = true; env.disable_block_gas_limit = true;)
/// and no gas prices were specified, lower the basefee to 0 to avoid breaking EVM invariants (basefee < feecap)
/// See https://github.com/ethereum/go-ethereum/blob/00294e9d28151122e955c7db4344f06724295ec5/core/vm/evm.go#L137
pub(crate) fn adjust_disabled_base_fee(env: &mut Environment) {
    if env.gas_price == U256::zero() {
        env.base_fee_per_gas = U256::zero();
    }
}

/// When l2 fees are disabled (ie. env.gas_price = 0), set fee configs to None to avoid breaking failing fee deductions
fn adjust_disabled_l2_fees(env: &Environment, vm_type: VMType) -> VMType {
    if env.gas_price == U256::zero()
        && let VMType::L2(fee_config) = vm_type
    {
        // Don't deduct fees if no gas price is set
        return VMType::L2(FeeConfig {
            operator_fee_config: None,
            l1_fee_config: None,
            ..fee_config
        });
    }
    vm_type
}

pub(crate) fn env_from_generic(
    tx: &GenericTransaction,
    header: &BlockHeader,
    db: &GeneralizedDatabase,
    vm_type: VMType,
) -> Result<Environment, VMError> {
    let chain_config = db.store.get_chain_config()?;
    let gas_price =
        calculate_gas_price_for_generic(tx, header.base_fee_per_gas.unwrap_or(INITIAL_BASE_FEE));
    let block_excess_blob_gas = header.excess_blob_gas;
    let config = EVMConfig::new_from_chain_config(&chain_config, header);
    // A field whose EIP is not active at the target block makes the call invalid. Blocks
    // never carry these transaction types before their fork, so only simulation needs the
    // check. Pre-merge forks are scheduled by block number, and `config.fork` never goes
    // below Paris, so the block number decides.
    // A missing `berlin_block` or `london_block` means LEVM runs that fork's rules, so the field is accepted.
    let before_block =
        |fork_block: Option<u64>| fork_block.is_some_and(|block| header.number < block);
    if !tx.access_list.is_empty() && before_block(chain_config.berlin_block) {
        return Err(TxValidationError::Type1TxPreFork.into());
    }
    if (tx.max_fee_per_gas.is_some() || tx.max_priority_fee_per_gas.is_some())
        && before_block(chain_config.london_block)
    {
        return Err(TxValidationError::Type2TxPreFork.into());
    }
    // The fields decide the type: blob hashes make the call a blob transaction, with a
    // zero cap when the caller sets none, as geth does.
    let max_fee_per_blob_gas = if tx.blob_versioned_hashes.is_empty() {
        tx.max_fee_per_blob_gas
    } else {
        Some(tx.max_fee_per_blob_gas.unwrap_or_default())
    };
    // A zero cap zeroes the blob base fee, as geth does.
    let base_blob_fee_per_gas = if max_fee_per_blob_gas.is_some_and(|cap| cap.is_zero()) {
        U256::zero()
    } else {
        get_base_fee_per_blob_gas(block_excess_blob_gas, &config)?
    };

    // slot_number: default a missing value to zero exactly like
    // `setup_env_with_config` (the block-execution env builder) does, rather
    // than erroring on Amsterdam+. A canonical Amsterdam header always carries
    // a slot — `validate_prague_header_fields` rejects one that doesn't, the
    // genesis builder fills in Some(0), and engine_newPayloadV5 requires the
    // field — so this branch is not reachable on a well-formed chain. It is
    // defense in depth, and it belongs on the execution side (where a missing
    // slot would be a consensus fault) rather than in simulation, whose job is
    // to predict what execution does: a header the executor would happily run
    // with SLOTNUM reading 0 must not make eth_call fail. That divergence is
    // reachable if a devnet's fork timestamps are moved so that Amsterdam
    // retroactively covers already-stored pre-Amsterdam headers.
    // For L2 chains, slot_number is always 0.
    let slot_number = if let VMType::L2(_) = vm_type {
        U256::zero()
    } else {
        header.slot_number.map(U256::from).unwrap_or(U256::zero())
    };

    Ok(Environment {
        origin: tx.from.0.into(),
        gas_limit: tx
            .gas
            .unwrap_or(get_max_allowed_gas_limit(header.gas_limit, config.fork)), // Ensure tx doesn't fail due to gas limit
        config,
        block_number: header.number,
        coinbase: header.coinbase,
        timestamp: header.timestamp,
        prev_randao: Some(header.prev_randao),
        slot_number,
        chain_id: chain_config.chain_id.into(),
        base_fee_per_gas: header.base_fee_per_gas.unwrap_or_default().into(),
        base_blob_fee_per_gas,
        gas_price,
        block_excess_blob_gas,
        block_blob_gas_used: header.blob_gas_used,
        tx_blob_hashes: tx.blob_versioned_hashes.clone(),
        tx_max_priority_fee_per_gas: tx.max_priority_fee_per_gas.map(U256::from),
        tx_max_fee_per_gas: tx.max_fee_per_gas.map(U256::from),
        tx_max_fee_per_blob_gas: max_fee_per_blob_gas,
        tx_nonce: tx.nonce.unwrap_or_default(),
        block_gas_limit: header.gas_limit,
        difficulty: header.difficulty,
        is_privileged: false,
        fee_token: tx.fee_token,
        disable_balance_check: false,
        // Every `env_from_generic` caller is a simulation RPC (eth_call,
        // eth_estimateGas, eth_createAccessList, debug_traceCall). Those run
        // relaxed messages with no nonce enforcement: a call object without
        // `nonce` defaults `tx_nonce` to 0 above, which the hook would otherwise
        // reject for any sender whose nonce is nonzero.
        disable_nonce_check: true,
        // Same reasoning: a caller passing a `gas` above the block allowance or above the
        // EIP-7825 per-transaction cap still expects an answer, because nothing is being
        // submitted. `eth_createAccessList` enforced both until now, which rejected call
        // objects that the other simulation RPCs answered, and which tools that pass the
        // block gas limit as `gas` hit routinely.
        disable_gas_allowance_check: true,
        // Same reasoning: a simulated call carries no signature, so EIP-3607 has nothing
        // to protect, and a contract as `from` is a normal thing to simulate.
        disable_sender_eoa_check: true,
        // The eth_call family emits no traceTransfers logs; that relaxation exists for
        // `eth_simulateV1`, which builds its environment through `setup_env` and opts
        // in there.
        trace_eth_transfers: false,
        // Lifted per caller: `eth_call` and `debug_traceCall` may spend their whole gas
        // limit on execution after Amsterdam, `eth_estimateGas` and `eth_createAccessList`
        // keep the transaction rule so their answers hold for a real transaction.
        disable_execution_gas_cap: false,
        is_system_call: false,
    })
}

/// Build a synthetic `Transaction` from a `GenericTransaction` for simulation paths.
///
/// Split out from `vm_from_generic` so the caller owns the resulting `Transaction` for at least
/// the VM's lifetime — `VM` now borrows its tx (`&'a Transaction`) instead of cloning it.
///
/// The envelope fields are carried over even though execution reads almost none of them,
/// because the L2 prices its L1 data fee from `Transaction::length()` — the RLP-encoded byte
/// count — and reserves that as gas before execution. Leaving them at their defaults made a
/// simulated transaction encode up to ~104 bytes shorter than the signed one it stands for
/// (a zero `U256` is one RLP byte, a real signature component is 33), so `eth_estimateGas`
/// under-reserved the L1 fee and the transaction it was estimating ran out of gas. The
/// signature is stamped at full width for the same reason, and deliberately at the maximum:
/// a real component can be shorter after leading-zero trimming, and over-reserving the L1
/// fee is safe where under-reserving is not.
fn generic_tx_to_transaction(tx: &GenericTransaction) -> Result<Transaction, VMError> {
    // Not read during execution — the sender comes from `env.origin` — so this only has to
    // encode to the same width as a real signature.
    let (signature_r, signature_s) = (U256::MAX, U256::MAX);
    let nonce = tx.nonce.unwrap_or_default();
    let gas_limit = tx.gas.unwrap_or_default();
    let max_fee_per_gas = tx.max_fee_per_gas.unwrap_or_default();
    let max_priority_fee_per_gas = tx.max_priority_fee_per_gas.unwrap_or_default();
    let chain_id = tx.chain_id.unwrap_or_default();

    Ok(match &tx.authorization_list {
        Some(authorization_list) => Transaction::EIP7702Transaction(EIP7702Transaction {
            to: match tx.to {
                TxKind::Call(to) => to,
                TxKind::Create => {
                    return Err(InternalError::msg("Generic Tx cannot be create type").into());
                }
            },
            value: tx.value,
            data: tx.input.clone(),
            access_list: tx
                .access_list
                .iter()
                .map(|list| (list.address, list.storage_keys.clone()))
                .collect(),
            authorization_list: authorization_list
                .iter()
                .map(|auth| Into::<AuthorizationTuple>::into(auth.clone()))
                .collect(),
            nonce,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            chain_id,
            signature_r,
            signature_s,
            ..Default::default()
        }),
        None => Transaction::EIP1559Transaction(EIP1559Transaction {
            to: tx.to.clone(),
            value: tx.value,
            data: tx.input.clone(),
            access_list: tx
                .access_list
                .iter()
                .map(|list| (list.address, list.storage_keys.clone()))
                .collect(),
            nonce,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            chain_id,
            signature_r,
            signature_s,
            ..Default::default()
        }),
    })
}

fn vm_from_generic<'a>(
    tx: &'a Transaction,
    env: Environment,
    db: &'a mut GeneralizedDatabase,
    vm_type: VMType,
    crypto: &'a dyn Crypto,
    stateless_validator: Option<&'a dyn StatelessValidator>,
) -> Result<VM<'a>, VMError> {
    let vm_type = adjust_disabled_l2_fees(&env, vm_type);
    VM::new(
        env,
        db,
        tx,
        LevmCallTracer::disabled(),
        vm_type,
        crypto,
        stateless_validator,
    )
}

pub fn get_max_allowed_gas_limit(block_gas_limit: u64, fork: Fork) -> u64 {
    // EIP-7825 imposes a flat per-tx gas cap (POST_OSAKA_GAS_LIMIT_CAP) from
    // Osaka through the BPO forks. Amsterdam supersedes it with the EIP-8037 2D
    // gas model: tx.gas may exceed the flat cap (the excess funds the state-gas
    // reservoir) and is instead bounded by block_gas_limit on the state
    // dimension, so capping the estimateGas ceiling at the flat value would
    // prevent convergence for state-heavy creations. Mirror the Osaka-only
    // gating used at the other cap sites (block validation, default_hook).
    if fork >= Fork::Osaka && fork < Fork::Amsterdam {
        POST_OSAKA_GAS_LIMIT_CAP
    } else {
        block_gas_limit
    }
}

/// Format a balance diff (signed wei) and try to identify it as a multiple of
/// well-known EIP-8037 state-gas constants (NEW_ACCOUNT, STORAGE_SET, AUTH_*),
/// scaled by a plausible gas_price. Best-effort hint to triage gas-accounting
/// drifts at a glance.
///
/// `dead_code` allowed: only reached via the L1 BAL-validation path, which is
/// not exercised in the L2 build profile so the per-crate analysis flags it.
#[allow(dead_code)]
fn describe_balance_diff(expected: U256, actual: U256) -> String {
    let (sign, mag) = if expected >= actual {
        ("+", expected - actual)
    } else {
        ("-", actual - expected)
    };
    let Ok(mag_u128) = u128::try_from(mag) else {
        return format!("{sign}{mag}");
    };
    if mag_u128 == 0 {
        return "0".to_string();
    }
    let cpsb: u128 = 1530;
    // EIP-8037 state-byte constants
    let consts = [
        ("NEW_ACCOUNT", 120u128),
        ("STORAGE_SET", 64),
        ("AUTH_BASE", 23),
        ("AUTH_TOTAL", 143),
    ];
    // Try common test gas_prices first, then 1 wei/gas as fallback.
    for &gp in &[10u128, 1, 7, 100, 1000, 1_000_000_000] {
        if !mag_u128.is_multiple_of(gp) {
            continue;
        }
        let gas = mag_u128 / gp;
        if !gas.is_multiple_of(cpsb) {
            continue;
        }
        let bytes = gas / cpsb;
        for (name, c) in consts {
            if bytes.is_multiple_of(c) {
                let n = bytes / c;
                return format!(
                    "{sign}{mag_u128} wei (= {gas} gas at {gp} wei/gas = {n}× {name}_state_gas)"
                );
            }
        }
    }
    format!("{sign}{mag_u128} wei")
}

// Exercises the rayon-parallel-BAL execution path (and shares its
// `rayon`-gated imports), so it only builds when that feature is on.
#[cfg(all(test, feature = "rayon"))]
mod bal_tests {
    use super::*;
    use ethrex_common::H256;
    use ethrex_common::types::AccountState;
    use ethrex_common::types::block_access_list::{
        AccountChanges, BalanceChange, NonceChange, SlotChange, StorageChange,
    };
    use ethrex_levm::errors::DatabaseError;

    fn addr(byte: u8) -> Address {
        let mut a = Address::zero();
        a.0[19] = byte;
        a
    }

    /// Minimal in-memory store for testing bal_to_account_updates.
    struct MockStore {
        accounts: FxHashMap<Address, AccountState>,
    }

    impl MockStore {
        fn new() -> Self {
            Self {
                accounts: FxHashMap::default(),
            }
        }

        fn with_account(mut self, address: Address, state: AccountState) -> Self {
            self.accounts.insert(address, state);
            self
        }
    }

    impl Database for MockStore {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(self.accounts.get(&address).copied().unwrap_or_default())
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
            Err(DatabaseError::Custom("not implemented".into()))
        }
        fn get_account_code(&self, _: H256) -> Result<ethrex_common::types::Code, DatabaseError> {
            Ok(ethrex_common::types::Code::from_bytecode(
                Bytes::new(),
                &ethrex_crypto::NativeCrypto,
            ))
        }
        fn get_code_metadata(
            &self,
            _: H256,
        ) -> Result<ethrex_common::types::CodeMetadata, DatabaseError> {
            Ok(ethrex_common::types::CodeMetadata { length: 0 })
        }
    }

    #[test]
    fn test_bal_to_account_updates_basic() {
        // Account with balance + nonce + storage changes → correct AccountUpdate
        let address = addr(1);
        let store = MockStore::new().with_account(
            address,
            AccountState {
                balance: U256::from(100),
                nonce: 5,
                code_hash: *EMPTY_KECCAK_HASH,
                storage_root: H256::zero(),
            },
        );

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address)
                .with_balance_changes(vec![
                    BalanceChange::new(1, U256::from(90)),
                    BalanceChange::new(2, U256::from(80)),
                ])
                .with_nonce_changes(vec![NonceChange::new(1, 6)])
                .with_storage_changes(vec![SlotChange::with_changes(
                    U256::from(42),
                    vec![StorageChange::new(1, U256::from(999))],
                )]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert_eq!(updates.len(), 1);
        let u = &updates[0];
        assert_eq!(u.address, address);
        assert!(!u.removed);
        let info = u.info.as_ref().unwrap();
        // Last balance entry wins
        assert_eq!(info.balance, U256::from(80));
        assert_eq!(info.nonce, 6);
        assert_eq!(info.code_hash, *EMPTY_KECCAK_HASH);
        // Storage
        let key = ethrex_common::utils::u256_to_h256(U256::from(42));
        assert_eq!(*u.added_storage.get(&key).unwrap(), U256::from(999));
    }

    #[test]
    fn test_bal_to_account_updates_highest_index_wins() {
        // Multiple changes per field: the last entry (highest index) wins.
        let address = addr(2);
        let store = MockStore::new().with_account(
            address,
            AccountState {
                balance: U256::from(1000),
                nonce: 0,
                code_hash: *EMPTY_KECCAK_HASH,
                storage_root: H256::zero(),
            },
        );

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address).with_balance_changes(vec![
                BalanceChange::new(1, U256::from(900)),
                BalanceChange::new(2, U256::from(800)),
                BalanceChange::new(3, U256::from(700)),
            ]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].info.as_ref().unwrap().balance, U256::from(700));
    }

    #[test]
    fn test_bal_to_account_updates_reads_only_skipped() {
        // Account with only storage_reads and no writes → no AccountUpdate.
        let address = addr(3);
        let store = MockStore::new();

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address).with_storage_reads(vec![U256::from(1)]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert!(updates.is_empty());
    }

    #[test]
    fn test_bal_to_account_updates_removal() {
        // Account removal (EIP-161): post-state empty but pre-state existed.
        let address = addr(4);
        let store = MockStore::new().with_account(
            address,
            AccountState {
                balance: U256::from(50),
                nonce: 1,
                code_hash: *EMPTY_KECCAK_HASH,
                storage_root: H256::zero(),
            },
        );

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address)
                .with_balance_changes(vec![BalanceChange::new(1, U256::zero())])
                .with_nonce_changes(vec![NonceChange::new(1, 0)]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].removed);
    }

    #[test]
    fn test_bal_to_account_updates_storage_zero() {
        // Storage slot set to 0 → included in added_storage (valid trie deletion).
        let address = addr(5);
        let store = MockStore::new();

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address).with_storage_changes(vec![SlotChange::with_changes(
                U256::from(7),
                vec![StorageChange::new(1, U256::zero())],
            )]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert_eq!(updates.len(), 1);
        let key = ethrex_common::utils::u256_to_h256(U256::from(7));
        assert_eq!(*updates[0].added_storage.get(&key).unwrap(), U256::zero());
    }

    #[test]
    fn test_bal_to_account_updates_code_deployment() {
        // Code deployment → correct code_hash computed.
        let address = addr(6);
        let store = MockStore::new();
        let code = Bytes::from(vec![0x60, 0x00, 0x60, 0x00, 0xf3]); // PUSH0 PUSH0 RETURN
        let expected_hash =
            ethrex_common::types::Code::from_bytecode(code.clone(), &ethrex_crypto::NativeCrypto)
                .hash;

        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address)
                .with_code_changes(vec![
                    ethrex_common::types::block_access_list::CodeChange::new(1, code.clone()),
                ])
                .with_nonce_changes(vec![NonceChange::new(1, 1)]),
        ]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert_eq!(updates.len(), 1);
        let u = &updates[0];
        assert_eq!(u.info.as_ref().unwrap().code_hash, expected_hash);
        assert_eq!(u.code.as_ref().unwrap().code(), &code[..]);
    }

    #[test]
    fn test_bal_to_account_updates_code_round_trip_to_prestate_is_noop() {
        let address = addr(7);
        let code_a = Bytes::from(vec![0xef, 0x01, 0x00, 0xaa]);
        let code_b = Bytes::from(vec![0xef, 0x01, 0x00, 0xbb]);
        let hash_a =
            ethrex_common::types::Code::from_bytecode(code_a.clone(), &ethrex_crypto::NativeCrypto)
                .hash;
        let mut store = MockStore::new();
        store.accounts.insert(
            address,
            ethrex_common::types::AccountState {
                nonce: 1,
                balance: U256::from(100),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: hash_a,
            },
        );

        let bal =
            BlockAccessList::from_accounts(vec![AccountChanges::new(address).with_code_changes(
                vec![
                    ethrex_common::types::block_access_list::CodeChange::new(1, code_b),
                    ethrex_common::types::block_access_list::CodeChange::new(2, code_a),
                ],
            )]);

        let updates = LEVM::bal_to_account_updates(&bal, &store).unwrap();
        assert!(updates.is_empty());
    }
}

#[cfg(test)]
mod system_call_coinbase_tests {
    //! Regression tests for the system-call coinbase collision. When a block's
    //! fee recipient (coinbase) equals the system contract being called,
    //! `generic_system_contract_levm`'s post-call coinbase restore must NOT clobber
    //! the storage write the system call just made; otherwise the write is dropped
    //! from the emitted state updates and the state root diverges from other clients.
    use super::*;
    use ethrex_common::types::{AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata};
    use ethrex_crypto::NativeCrypto;
    use ethrex_levm::db::Database;
    use ethrex_levm::errors::DatabaseError;
    use std::sync::Arc;

    // EIP-2935 history-contract runtime bytecode.
    const HISTORY_RUNTIME_CODE: &str = concat!(
        "3373fffffffffffffffffffffffffffffffffffffffe1460465760203603604257",
        "5f35600143038111604257611fff81430311604257611fff900654",
        "5f5260205ff35b5f5ffd5b5f35611fff60014303065500",
    );

    struct Store {
        chain_config: ChainConfig,
        history_code: Code,
    }

    impl Database for Store {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            if address == HISTORY_STORAGE_ADDRESS.address {
                return Ok(AccountState {
                    nonce: 1,
                    code_hash: self.history_code.hash,
                    ..Default::default()
                });
            }
            Ok(AccountState::default())
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(self.chain_config)
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            if code_hash == self.history_code.hash {
                return Ok(self.history_code.clone());
            }
            Ok(Code::default())
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            let length = if code_hash == self.history_code.hash {
                self.history_code.len() as u64
            } else {
                0
            };
            Ok(CodeMetadata { length })
        }
    }

    fn history_code() -> Code {
        let bytes = hex::decode(HISTORY_RUNTIME_CODE).expect("history runtime code is valid hex");
        Code::from_bytecode(Bytes::from(bytes), &NativeCrypto)
    }

    fn prague_db() -> GeneralizedDatabase {
        GeneralizedDatabase::new(Arc::new(Store {
            chain_config: ChainConfig {
                prague_time: Some(0),
                ..Default::default()
            },
            history_code: history_code(),
        }))
    }

    fn parent_hash_value(parent_hash: H256) -> U256 {
        U256::from_big_endian(parent_hash.as_bytes())
    }

    fn history_slot(block_number: u64) -> H256 {
        H256::from_low_u64_be((block_number - 1) % 8191)
    }

    /// Run the EIP-2935 system call for block 42 with the given fee recipient and
    /// return (slot value cached on the history contract, emitted state updates,
    /// parent hash).
    fn run_history_update(coinbase: Address) -> (Option<U256>, Vec<AccountUpdate>, H256) {
        let mut db = prague_db();
        let parent_hash = H256::from_low_u64_be(0x2935);
        let block_number = 42;
        let header = BlockHeader {
            parent_hash,
            coinbase,
            number: block_number,
            timestamp: 1,
            ..Default::default()
        };

        LEVM::process_block_hash_history(&header, &mut db, VMType::L1, &NativeCrypto)
            .expect("history system call executes");

        let slot = history_slot(block_number);
        let stored_value = db
            .current_accounts_state
            .get(&HISTORY_STORAGE_ADDRESS.address)
            .and_then(|account| account.storage.get(&slot).copied());
        let updates =
            LEVM::get_state_transitions(&mut db).expect("state transitions are generated");

        (stored_value, updates, parent_hash)
    }

    fn assert_history_write_emitted(coinbase: Address) {
        let (stored_value, updates, parent_hash) = run_history_update(coinbase);
        let slot = history_slot(42);
        assert_eq!(
            stored_value,
            Some(parent_hash_value(parent_hash)),
            "history storage must hold the parent hash after the system call"
        );
        assert!(
            updates.iter().any(|update| {
                update.address == HISTORY_STORAGE_ADDRESS.address
                    && update.added_storage.get(&slot) == Some(&parent_hash_value(parent_hash))
            }),
            "the history-contract storage write must be emitted as a state update"
        );
    }

    #[test]
    fn ordinary_coinbase_preserves_history_storage_write() {
        assert_history_write_emitted(Address::from_low_u64_be(0xbeef));
    }

    /// Regression: a fee recipient equal to the EIP-2935 history contract must not
    /// cause the system call's storage write to be dropped by the coinbase restore.
    #[test]
    fn history_address_coinbase_preserves_history_storage_write() {
        assert_history_write_emitted(HISTORY_STORAGE_ADDRESS.address);
    }
}

/// Tests for EIP-8079 burned_fees computation in execute_block (LStar-gated).
///
/// Shares the non-guest execution path's `rayon`-gated imports
/// (`EMPTY_KECCAK_HASH`, `FxHashMap`, `Database`), so it only builds with rayon.
#[cfg(all(test, feature = "rayon"))]
mod burned_fees_tests {
    use super::*;
    use ethrex_common::{
        constants::{DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH},
        types::{AccountState, Block, BlockBody, BlockHeader, ChainConfig, Code, CodeMetadata},
        utils::keccak,
    };
    use ethrex_crypto::NativeCrypto;
    use ethrex_levm::errors::DatabaseError;
    use ethrex_rlp::encode::PayloadRLPEncode;

    // ── helpers ─────────────────────────────────────────────────────────────

    fn lstar_chain_config() -> ChainConfig {
        ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            terminal_total_difficulty: Some(0),
            terminal_total_difficulty_passed: true,
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            amsterdam_time: Some(0),
            lstar_time: Some(0),
            ..Default::default()
        }
    }

    fn amsterdam_chain_config() -> ChainConfig {
        ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            terminal_total_difficulty: Some(0),
            terminal_total_difficulty_passed: true,
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            amsterdam_time: Some(0),
            lstar_time: None, // no LStar → burned_fees must be None
            ..Default::default()
        }
    }

    // ── mock database ────────────────────────────────────────────────────────

    struct MockDB {
        chain_config: ChainConfig,
        accounts: FxHashMap<Address, (AccountState, Bytes)>,
        /// Pre-set storage values (address, slot) → value.
        storage: FxHashMap<(Address, H256), U256>,
    }

    impl MockDB {
        fn new(chain_config: ChainConfig) -> Self {
            Self {
                chain_config,
                accounts: FxHashMap::default(),
                storage: FxHashMap::default(),
            }
        }

        fn with_account(mut self, address: Address, balance: U256, code: Option<Bytes>) -> Self {
            let code_bytes = code.unwrap_or_default();
            let code_hash = if code_bytes.is_empty() {
                *EMPTY_KECCAK_HASH
            } else {
                keccak(&code_bytes)
            };
            let state = AccountState {
                nonce: 0,
                balance,
                storage_root: H256::zero(),
                code_hash,
            };
            self.accounts.insert(address, (state, code_bytes));
            self
        }

        fn with_storage(mut self, address: Address, slot: H256, value: U256) -> Self {
            self.storage.insert((address, slot), value);
            self
        }
    }

    impl Database for MockDB {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(self
                .accounts
                .get(&address)
                .map(|(s, _)| *s)
                .unwrap_or_default())
        }

        fn get_storage_value(&self, address: Address, slot: H256) -> Result<U256, DatabaseError> {
            Ok(self
                .storage
                .get(&(address, slot))
                .copied()
                .unwrap_or_default())
        }

        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }

        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(self.chain_config)
        }

        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            let crypto = NativeCrypto;
            for (state, bytecode) in self.accounts.values() {
                if state.code_hash == code_hash && !bytecode.is_empty() {
                    return Ok(Code::from_bytecode(bytecode.clone(), &crypto));
                }
            }
            Ok(Code::from_bytecode(Bytes::new(), &crypto))
        }

        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            for (state, bytecode) in self.accounts.values() {
                if state.code_hash == code_hash {
                    return Ok(CodeMetadata {
                        length: bytecode.len() as u64,
                    });
                }
            }
            Ok(CodeMetadata { length: 0 })
        }
    }

    // ── signing ──────────────────────────────────────────────────────────────

    const PRIVATE_KEY: [u8; 32] = [
        0x4c, 0x08, 0x83, 0xa6, 0x91, 0x02, 0x93, 0x7d, 0x62, 0x31, 0x47, 0x1b, 0x5d, 0xbb, 0x62,
        0x04, 0xfe, 0x51, 0x29, 0x61, 0x70, 0x82, 0x79, 0x2a, 0xe4, 0x68, 0xd0, 0x1a, 0x3f, 0x36,
        0x23, 0x18,
    ];

    fn sender_address() -> Address {
        use k256::ecdsa::SigningKey;
        let signing_key = SigningKey::from_bytes(&PRIVATE_KEY.into()).expect("valid key");
        let uncompressed_pub = signing_key.verifying_key().to_encoded_point(false);
        let pub_hash = keccak(&uncompressed_pub.as_bytes()[1..]);
        Address::from_slice(&pub_hash.0[12..])
    }

    /// Build a signed EIP-1559 ETH transfer.
    /// base_fee = BASE_FEE, gas_limit = 21_000 → gas_spent = 21_000 (no refunds).
    fn signed_eth_transfer(to: Address, nonce: u64, base_fee: u64) -> Transaction {
        use k256::ecdsa::SigningKey;

        let tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: base_fee + 10,
            gas_limit: 21_000,
            to: TxKind::Call(to),
            value: U256::zero(),
            ..Default::default()
        };

        // Signing hash: [0x02] || RLP(chain_id, nonce, max_priority, max_fee, gas, to, value, data, access_list)
        let mut buf = vec![0x02u8];
        tx.encode_payload(&mut buf);
        let hash = keccak(&buf);

        let signing_key = SigningKey::from_bytes(&PRIVATE_KEY.into()).expect("valid key");
        let (sig, rid) = signing_key
            .sign_prehash_recoverable(&hash.0)
            .expect("sign ok");
        let sig_bytes = sig.to_bytes();

        Transaction::EIP1559Transaction(EIP1559Transaction {
            signature_r: U256::from_big_endian(&sig_bytes[..32]),
            signature_s: U256::from_big_endian(&sig_bytes[32..]),
            signature_y_parity: rid.to_byte().into(),
            ..tx
        })
    }

    // STOP opcode: system contracts need non-empty code (EIP-7002/7251 check).
    const STOP_BYTECODE: &[u8] = &[0x00];

    fn make_block_with_tx(tx: Transaction, base_fee: u64) -> Block {
        let header = BlockHeader {
            parent_hash: H256::zero(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            number: 1,
            gas_limit: 1_000_000,
            timestamp: 1,
            base_fee_per_gas: Some(base_fee),
            withdrawals_root: Some(H256::zero()),
            requests_hash: Some(*DEFAULT_REQUESTS_HASH),
            // No parent_beacon_block_root → skip beacon-root system call.
            parent_beacon_block_root: None,
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        Block::new(header, body)
    }

    fn make_gen_db(chain_config: ChainConfig) -> GeneralizedDatabase {
        let sender = sender_address();
        let stop = Bytes::from_static(STOP_BYTECODE);
        let mock = MockDB::new(chain_config)
            // Fund the sender with enough ETH to pay for gas + priority fee.
            .with_account(sender, U256::from(1_000_000_000u64), None)
            // Prague system contracts require non-empty code (EIP-7002/7251).
            .with_account(
                WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            .with_account(
                CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            // EIP-8282 (Amsterdam) builder predeploys require non-empty code.
            .with_account(
                BUILDER_DEPOSIT_CONTRACT_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            .with_account(
                BUILDER_EXIT_CONTRACT_ADDRESS.address,
                U256::zero(),
                Some(stop),
            );
        GeneralizedDatabase::new(Arc::new(mock))
    }

    // Contract bytecode: PUSH1 0x00, PUSH1 0x00, SSTORE, STOP
    // Clears storage slot 0.  When the slot's initial value is non-zero, the
    // EIP-3529 "SSTORE_CLEARS_SCHEDULE" refund of 4800 gas is applied, making
    // gas_used > gas_spent so block_gas_used ≠ cumulative_gas_used.
    const SSTORE_CLEAR_BYTECODE: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0x55, 0x00];

    /// Build a signed EIP-1559 call to `to` with an explicit gas limit.
    fn signed_call_tx(to: Address, nonce: u64, base_fee: u64, gas_limit: u64) -> Transaction {
        use k256::ecdsa::SigningKey;

        let tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: base_fee + 10,
            gas_limit,
            to: TxKind::Call(to),
            value: U256::zero(),
            ..Default::default()
        };

        let mut buf = vec![0x02u8];
        tx.encode_payload(&mut buf);
        let hash = keccak(&buf);

        let signing_key = SigningKey::from_bytes(&PRIVATE_KEY.into()).expect("valid key");
        let (sig, rid) = signing_key
            .sign_prehash_recoverable(&hash.0)
            .expect("sign ok");
        let sig_bytes = sig.to_bytes();

        Transaction::EIP1559Transaction(EIP1559Transaction {
            signature_r: U256::from_big_endian(&sig_bytes[..32]),
            signature_s: U256::from_big_endian(&sig_bytes[32..]),
            signature_y_parity: rid.to_byte().into(),
            ..tx
        })
    }

    /// DB with SSTORE_CLEAR_BYTECODE deployed at `contract_addr` and slot 0 = 1.
    /// The sender has extra ETH to cover the higher gas_limit in the call tx.
    fn make_gen_db_sstore_clear(
        chain_config: ChainConfig,
        contract_addr: Address,
    ) -> GeneralizedDatabase {
        let sender = sender_address();
        let stop = Bytes::from_static(STOP_BYTECODE);
        let mock = MockDB::new(chain_config)
            .with_account(sender, U256::from(100_000_000_000u64), None)
            .with_account(
                WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            .with_account(
                CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            // EIP-8282 (Amsterdam) builder predeploys require non-empty code.
            .with_account(
                BUILDER_DEPOSIT_CONTRACT_ADDRESS.address,
                U256::zero(),
                Some(stop.clone()),
            )
            .with_account(
                BUILDER_EXIT_CONTRACT_ADDRESS.address,
                U256::zero(),
                Some(stop),
            )
            .with_account(
                contract_addr,
                U256::zero(),
                Some(Bytes::from_static(SSTORE_CLEAR_BYTECODE)),
            )
            // Slot 0 = 1 so SSTORE(0, 0) transitions 1→0, triggering EIP-3529 refund.
            .with_storage(contract_addr, H256::zero(), U256::one());
        GeneralizedDatabase::new(Arc::new(mock))
    }

    // ── tests ────────────────────────────────────────────────────────────────

    #[test]
    fn test_burned_fees_block_aggregate() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        const BASE_FEE: u64 = 10;
        // Simple ETH transfer, no blobs (blob_gas_used = 0, blob_base_fee = 0).
        // The exact gas charged depends on the active fork's gas model, so this test
        // verifies the burned_fees FORMULA against the block's actual post-refund gas
        // (rather than a hardcoded amount) plus the execute_block ↔ execute_block_pipeline
        // cross-path consistency and the LStar gate. The refund-sensitive case lives in
        // test_burned_fees_post_refund_discriminating.

        let recipient = Address::from_low_u64_be(0xBEEF);
        let tx = signed_eth_transfer(recipient, 0, BASE_FEE);
        let block = make_block_with_tx(tx, BASE_FEE);
        let crypto = NativeCrypto;

        // (a) execute_block path
        let mut db1 = make_gen_db(lstar_chain_config());
        let (result, _bal) = LEVM::execute_block(&block, &mut db1, VMType::L1, &crypto, None)
            .expect("execute_block succeeded");
        let cumulative = result
            .receipts
            .last()
            .map(|r| r.cumulative_gas_used)
            .unwrap_or(0);
        let expected = compute_burned_fees(BASE_FEE, cumulative, 0, 0);
        assert_eq!(
            result.burned_fees,
            Some(expected),
            "execute_block: burned_fees must equal base_fee * post-refund gas ({cumulative})"
        );

        // (b) execute_block_pipeline path (sequential: no BAL provided)
        let mut db2 = make_gen_db(lstar_chain_config());
        let (tx_sender, _rx) = mpsc::channel();
        let queue_len = AtomicUsize::new(0);
        let tx2 = signed_eth_transfer(recipient, 0, BASE_FEE);
        let block2 = make_block_with_tx(tx2, BASE_FEE);
        let (result_pipeline, _bal) = LEVM::execute_block_pipeline(
            &block2,
            &mut db2,
            VMType::L1,
            Some(tx_sender),
            &queue_len,
            &crypto,
            None, // no BAL → sequential path
            false,
            None,
            None,
        )
        .expect("execute_block_pipeline succeeded");
        assert_eq!(
            result_pipeline.burned_fees, result.burned_fees,
            "execute_block_pipeline: burned_fees must match execute_block (production/verification consistency)"
        );

        // (c) pre-LStar → None
        let tx3 = signed_eth_transfer(recipient, 0, BASE_FEE);
        let block3 = make_block_with_tx(tx3, BASE_FEE);
        let mut db3 = make_gen_db(amsterdam_chain_config());
        let (result_pre_lstar, _) =
            LEVM::execute_block(&block3, &mut db3, VMType::L1, &crypto, None)
                .expect("pre-LStar execute_block succeeded");
        assert_eq!(
            result_pre_lstar.burned_fees, None,
            "pre-LStar: burned_fees must be None"
        );
    }

    /// Discriminating test: a transaction with an EIP-3529 SSTORE refund makes
    /// `block_gas_used` (pre-refund) differ from `cumulative_gas_used` (post-refund).
    /// The correct `burned_fees` uses post-refund gas; using `block_gas_used` would
    /// over-count by `base_fee * refund_amount`.
    ///
    /// Gas analysis (Prague + Amsterdam era):
    ///   intrinsic = 21 000
    ///   PUSH1 + PUSH1 = 6
    ///   SSTORE cold (original=1, new=0): cold-access 2100 + warm-reset 2900 = 5 000
    ///     refund = SSTORE_CLEARS_SCHEDULE = 4 800 (≤ 26 006 / 5 = 5 201, so full refund)
    ///   gas_used = 26 006, gas_spent = 21 206
    ///
    /// With the wrong code (block_gas_used = 26 006):
    ///   burned_fees = 10 * 26 006 = 260 060  ← test FAILS
    /// After the fix (cumulative_gas_used = 21 206):
    ///   burned_fees = 10 * 21 206 = 212 060  ← test PASSES
    #[test]
    fn test_burned_fees_post_refund_discriminating() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        const BASE_FEE: u64 = 10;
        // Gas limit must exceed gas_used (26 006); 100 000 is ample.
        const TX_GAS_LIMIT: u64 = 100_000;

        let contract_addr = Address::from_low_u64_be(0xC0DEBEEF);
        let crypto = NativeCrypto;

        // ── (a) execute_block path (site 1) ───────────────────────────────────
        let tx_a = signed_call_tx(contract_addr, 0, BASE_FEE, TX_GAS_LIMIT);
        let block_a = make_block_with_tx(tx_a, BASE_FEE);
        let mut db_a = make_gen_db_sstore_clear(lstar_chain_config(), contract_addr);
        let (result_a, _) = LEVM::execute_block(&block_a, &mut db_a, VMType::L1, &crypto, None)
            .expect("execute_block with SSTORE clear succeeded");

        let cumulative_a = result_a.receipts[0].cumulative_gas_used;
        // Discriminating guard: the refund must have happened.
        assert!(
            result_a.block_gas_used > cumulative_a,
            "SSTORE refund must cause block_gas_used ({}) > cumulative_gas_used ({})",
            result_a.block_gas_used,
            cumulative_a,
        );
        // Correct burned_fees uses post-refund cumulative_gas_used, not block_gas_used.
        assert_eq!(
            result_a.burned_fees,
            Some(BASE_FEE * cumulative_a),
            "execute_block: burned_fees must use post-refund gas (cumulative={}, block_gas_used={})",
            cumulative_a,
            result_a.block_gas_used,
        );

        // ── (b) execute_block_pipeline sequential path (site 3, no BAL) ──────
        let tx_b = signed_call_tx(contract_addr, 0, BASE_FEE, TX_GAS_LIMIT);
        let block_b = make_block_with_tx(tx_b, BASE_FEE);
        let mut db_b = make_gen_db_sstore_clear(lstar_chain_config(), contract_addr);
        let (tx_sender_b, _rx_b) = mpsc::channel();
        let queue_len_b = AtomicUsize::new(0);
        let (result_b, _) = LEVM::execute_block_pipeline(
            &block_b,
            &mut db_b,
            VMType::L1,
            Some(tx_sender_b),
            &queue_len_b,
            &crypto,
            None, // no BAL → sequential path (site 3)
            false,
            None,
            None,
        )
        .expect("execute_block_pipeline sequential with SSTORE clear succeeded");

        let cumulative_b = result_b.receipts[0].cumulative_gas_used;
        assert!(
            result_b.block_gas_used > cumulative_b,
            "sequential pipeline: SSTORE refund must be present",
        );
        assert_eq!(
            result_b.burned_fees,
            Some(BASE_FEE * cumulative_b),
            "execute_block_pipeline (sequential): burned_fees must use post-refund gas",
        );

        // ── (c) execute_block_pipeline parallel path (site 2, with BAL) ──────
        // Generate BAL via execute_block, then re-execute using that BAL.
        let tx_c = signed_call_tx(contract_addr, 0, BASE_FEE, TX_GAS_LIMIT);
        let block_c = make_block_with_tx(tx_c, BASE_FEE);
        let mut db_c1 = make_gen_db_sstore_clear(lstar_chain_config(), contract_addr);
        let (_, bal_c) = LEVM::execute_block(&block_c, &mut db_c1, VMType::L1, &crypto, None)
            .expect("BAL generation succeeded");
        let bal_c = bal_c.expect("LStar must produce a BAL");

        let mut db_c2 = make_gen_db_sstore_clear(lstar_chain_config(), contract_addr);
        let (tx_sender_c, _rx_c) = mpsc::channel();
        let queue_len_c = AtomicUsize::new(0);
        let (result_c, _) = LEVM::execute_block_pipeline(
            &block_c,
            &mut db_c2,
            VMType::L1,
            Some(tx_sender_c),
            &queue_len_c,
            &crypto,
            Some(std::sync::Arc::new(bal_c)), // ← parallel path (site 2)
            true,
            None,
            None,
        )
        .expect("execute_block_pipeline parallel with SSTORE clear succeeded");

        let cumulative_c = result_c.receipts[0].cumulative_gas_used;
        assert!(
            result_c.block_gas_used > cumulative_c,
            "parallel pipeline: SSTORE refund must be present",
        );
        assert_eq!(
            result_c.burned_fees,
            Some(BASE_FEE * cumulative_c),
            "execute_block_pipeline (parallel): burned_fees must use post-refund gas",
        );

        // ── cross-path consistency ─────────────────────────────────────────────
        assert_eq!(
            result_a.burned_fees, result_b.burned_fees,
            "execute_block vs sequential pipeline: burned_fees must match",
        );
        assert_eq!(
            result_a.burned_fees, result_c.burned_fees,
            "execute_block vs parallel pipeline: burned_fees must match",
        );

        // ── (d) pre-LStar → None ──────────────────────────────────────────────
        let tx_d = signed_call_tx(contract_addr, 0, BASE_FEE, TX_GAS_LIMIT);
        let block_d = make_block_with_tx(tx_d, BASE_FEE);
        let mut db_d = make_gen_db_sstore_clear(amsterdam_chain_config(), contract_addr);
        let (result_d, _) = LEVM::execute_block(&block_d, &mut db_d, VMType::L1, &crypto, None)
            .expect("pre-LStar with SSTORE clear succeeded");
        assert_eq!(
            result_d.burned_fees, None,
            "pre-LStar: burned_fees must be None"
        );
    }
}

#[cfg(test)]
mod simulated_tx_encoding_tests {
    //! The L2 prices its L1 data fee from `Transaction::length()` and reserves that
    //! as gas before execution, so a simulated transaction must never encode shorter
    //! than the signed one it stands for — otherwise `eth_estimateGas` reserves less
    //! L1 fee gas than the transaction it is estimating will need, and that
    //! transaction runs out of gas at exactly the estimate.
    //!
    //! This was reached through the L2 fee-token integration test, which submits the
    //! estimate verbatim. It only surfaced once the estimate became exact; the search's
    //! former 1.5% tolerance had been absorbing the shortfall.
    use super::*;
    use ethrex_common::types::GenericTransaction;
    use ethrex_rlp::encode::RLPEncode;

    /// The transaction the SDK signs and sends after estimating, with signature
    /// components at the width secp256k1 actually produces.
    fn signed_equivalent(gas_limit: u64, data: Bytes) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 9_999,
            nonce: 42,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 2_000_000_000,
            gas_limit,
            to: TxKind::Create,
            value: U256::from(1u64),
            data,
            access_list: vec![],
            signature_y_parity: 1u8.into(),
            signature_r: U256::MAX,
            signature_s: U256::MAX,
            ..Default::default()
        })
    }

    fn generic(gas_limit: u64, data: Bytes) -> GenericTransaction {
        GenericTransaction {
            to: TxKind::Create,
            value: U256::from(1u64),
            input: data,
            nonce: Some(42),
            gas: Some(gas_limit),
            max_fee_per_gas: Some(2_000_000_000),
            max_priority_fee_per_gas: Some(1_000_000_000),
            chain_id: Some(9_999),
            ..Default::default()
        }
    }

    #[test]
    fn simulated_tx_never_encodes_shorter_than_the_signed_one() {
        for (gas_limit, data) in [
            (21_000u64, Bytes::new()),
            (150_000, Bytes::from_static(&[0x60, 0x00, 0x60, 0x00])),
            (5_000_000, Bytes::from(vec![0xab; 4_096])),
        ] {
            let simulated = generic_tx_to_transaction(&generic(gas_limit, data.clone()))
                .expect("conversion should succeed");
            let signed = signed_equivalent(gas_limit, data.clone());
            assert!(
                simulated.length() >= signed.length(),
                "simulated tx encodes {} bytes, signed one {} — the L2 would under-reserve \
                 the L1 fee by the difference (gas_limit {gas_limit}, {} data bytes)",
                simulated.length(),
                signed.length(),
                data.len(),
            );
        }
    }
}

#[cfg(all(test, feature = "rayon"))]
mod first_failure_by_key_tests {
    use super::first_failure_by_key;
    use ethrex_common::seeded_hash::SeededHashMap;

    /// Entries that fail per map. Naming whichever one a seeded map walks to first would
    /// name the lowest with probability 1/256.
    const FAILING: u64 = 256;

    #[test]
    fn names_the_lowest_failing_key() {
        // Even keys pass, odd keys fail: the lowest failure is 1, behind a passing 0.
        let map: SeededHashMap<u64, ()> = (0..2 * FAILING).map(|key| (key, ())).collect();
        let result = first_failure_by_key(&map, |key, _| match key % 2 {
            0 => Ok(()),
            _ => Err(*key),
        });
        assert_eq!(result, Err(1));
    }

    #[test]
    fn walks_a_passing_map_once() {
        let map: SeededHashMap<u64, ()> = (0..FAILING).map(|key| (key, ())).collect();
        let mut checked = 0;
        let result: Result<(), ()> = first_failure_by_key(&map, |_, _| {
            checked += 1;
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(checked, FAILING);
    }

    #[test]
    fn names_the_lowest_failure_of_a_nested_map() {
        // The lowest failing outer key whose inner map fails, then the lowest inner key.
        let map: SeededHashMap<u64, SeededHashMap<u64, ()>> = (0..FAILING)
            .map(|outer| {
                let inner = (0..FAILING).map(|key| (key, ())).collect();
                (outer, inner)
            })
            .collect();
        let result = first_failure_by_key(&map, |outer, inner| {
            first_failure_by_key(inner, |key, _| match (*outer >= 7, *key >= 3) {
                (true, true) => Err((*outer, *key)),
                _ => Ok(()),
            })
        });
        assert_eq!(result, Err((7, 3)));
    }
}

#[cfg(all(test, feature = "rayon"))]
mod sequential_execution_reason_tests {
    use super::sequential_execution_reason;

    #[test]
    fn names_the_first_gate_that_rules_out_parallel() {
        assert_eq!(sequential_execution_reason(true, true, true), None);
        assert_eq!(
            sequential_execution_reason(false, false, false),
            Some("no-access-list")
        );
        assert_eq!(
            sequential_execution_reason(true, false, false),
            Some("pre-amsterdam")
        );
        assert_eq!(
            sequential_execution_reason(true, true, false),
            Some("disabled")
        );
    }
}

#[cfg(all(test, feature = "rayon"))]
mod warm_split_tests {
    use super::*;
    use ethrex_common::types::EIP1559Transaction;

    fn tx(gas_limit: u64, nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            gas_limit,
            nonce,
            ..Default::default()
        })
    }

    fn sender(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    /// A sender holding more than an eighth of the block's gas limit SHALL be warmed one
    /// transaction per unit, with every other sender left whole and units in block order.
    #[test]
    fn a_heavy_sender_is_split_into_one_unit_per_transaction() {
        // One sender with 7 x 6M gas next to 20 small senders.
        let heavy: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        let light: Vec<Transaction> = (0..20).map(|_| tx(100_000, 0)).collect();
        let mut txs_with_sender: Vec<(&Transaction, Address)> =
            heavy.iter().map(|t| (t, sender(1))).collect();
        txs_with_sender.extend(
            light
                .iter()
                .enumerate()
                .map(|(i, t)| (t, sender(i as u64 + 2))),
        );

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        let split: Vec<_> = units.iter().filter(|u| u.split).collect();
        assert_eq!(split.len(), 7);
        assert!(
            split
                .iter()
                .all(|u| u.sender == sender(1) && u.txs.len() == 1)
        );
        assert_eq!(units.iter().filter(|u| !u.split).count(), 20);
        assert!(
            units
                .windows(2)
                .all(|pair| pair[0].first_position() <= pair[1].first_position()),
            "units follow the block order of their first transaction"
        );
    }

    /// A sender whose padded-limit neighbours dilute it to about a fifth of the block's gas
    /// limit SHALL still be split.
    #[test]
    fn a_batch_sender_diluted_by_padded_limits_is_still_split() {
        let heavy: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        // 150M of declared gas from 100 other senders: a 22% share for the heavy sender.
        let others: Vec<Transaction> = (0..100).map(|_| tx(1_500_000, 0)).collect();
        let mut txs_with_sender: Vec<(&Transaction, Address)> =
            heavy.iter().map(|t| (t, sender(1))).collect();
        txs_with_sender.extend(
            others
                .iter()
                .enumerate()
                .map(|(i, t)| (t, sender(i as u64 + 2))),
        );

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.iter().filter(|u| u.split).count(), 7);
        assert_eq!(units.iter().filter(|u| !u.split).count(), 100);
    }

    /// A block whose senders all hold less than an eighth of its gas limit SHALL keep one
    /// unit per sender, so each sender's transactions still see their predecessors' writes,
    /// even when each of them is above a worker's fair share.
    #[test]
    fn a_block_without_a_heavy_sender_keeps_whole_groups() {
        let txs: Vec<Transaction> = (0..30).map(|n| tx(200_000, n % 3)).collect();
        let txs_with_sender: Vec<(&Transaction, Address)> = txs
            .iter()
            .enumerate()
            .map(|(i, t)| (t, sender((i / 3) as u64)))
            .collect();

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.len(), 10);
        assert!(units.iter().all(|u| !u.split && u.txs.len() == 3));
    }

    /// A sender with a single transaction has nothing to split, however heavy it is.
    #[test]
    fn a_single_transaction_sender_is_never_split() {
        let big = tx(30_000_000, 0);
        let small = tx(21_000, 0);
        let txs_with_sender = vec![(&big, sender(1)), (&small, sender(2))];

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 12);

        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|u| !u.split));
    }

    /// The threshold SHALL never fall below a worker's fair share: with a single worker no
    /// group can exceed the whole block, so nothing is split.
    #[test]
    fn one_worker_never_splits() {
        let txs: Vec<Transaction> = (0..7).map(|n| tx(6_000_000, n)).collect();
        let txs_with_sender: Vec<(&Transaction, Address)> =
            txs.iter().map(|t| (t, sender(1))).collect();

        let units = split_heavy_sender_groups(group_by_sender(&txs_with_sender), 1);

        assert_eq!(units.len(), 1);
        assert!(!units[0].split);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod reuse_tests {
    use super::*;
    use ethrex_common::types::{
        AccountInfo, AccountState, ChainConfig, CodeMetadata, EIP1559Transaction,
    };
    use ethrex_levm::db::Database;
    use ethrex_levm::errors::DatabaseError;

    fn sender() -> Address {
        Address::repeat_byte(1)
    }

    fn pool() -> Address {
        Address::repeat_byte(2)
    }

    fn coinbase() -> Address {
        Address::repeat_byte(3)
    }

    fn header() -> BlockHeader {
        BlockHeader {
            coinbase: coinbase(),
            number: 100,
            timestamp: 1_700_000_012,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            excess_blob_gas: Some(0),
            prev_randao: H256::repeat_byte(0xaa),
            ..Default::default()
        }
    }

    fn key() -> H256 {
        H256::from_low_u64_be(7)
    }

    /// Every account has nonce 4 and balance 100; every slot holds 5.
    struct Store;

    impl Database for Store {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState {
                nonce: 4,
                balance: U256::from(100),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::from(5))
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Code::from_bytecode_unchecked(Bytes::new(), code_hash))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    /// An account as the store holds it, with `nonce` and `balance`.
    fn snapshot(nonce: u64, balance: u64) -> AccountSnapshot {
        let mut snapshot = AccountSnapshot::of(db().get_account(sender()).unwrap());
        snapshot.info = AccountInfo {
            nonce,
            balance: U256::from(balance),
            ..snapshot.info
        };
        snapshot
    }

    /// The sender at nonce 4 paid 10 and moved the pool's slot from 5 to 6.
    fn warmed_with_reads(reads: TxReads) -> WarmedTx {
        let CompiledReads {
            sender_nonce,
            account_reads,
            slot_reads,
        } = WarmedTx::compile_reads(reads, sender());
        WarmedTx {
            sender_nonce,
            account_reads,
            slot_reads,
            accounts: vec![AccountWrite {
                address: sender(),
                before_balance: U256::from(100),
                before_nonce: 4,
                after: snapshot(5, 90),
            }],
            slots: vec![SlotWrite {
                address: pool(),
                key: key(),
                before: U256::from(5),
                after: U256::from(6),
            }],
            codes: Vec::new(),
            coinbase_credit: U256::from(3),
            coinbase_touch: None,
            env_reads: BlockEnvReads::default(),
            cold_checked_addresses: Vec::new(),
            block_hash_reads: Vec::new(),
            prewarm_env: None,
            base_is_parent_store: false,
            base_parent_store: None,
            logs_bloom: None,
            provenance: CaptureProvenance::new(
                H256::zero(),
                sender(),
                header().parent_hash,
                0,
                &EVMConfig::new_from_chain_config(&ChainConfig::default(), &header()),
                None,
            ),
            report: ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
        }
    }

    fn base_reads() -> TxReads {
        let mut reads = TxReads::default();
        reads.accounts.insert(sender(), snapshot(4, 100));
        reads.accounts.insert(pool(), snapshot(4, 100));
        reads.slots.insert((pool(), key()), U256::from(5));
        reads
    }

    fn warmed() -> WarmedTx {
        warmed_with_reads(base_reads())
    }

    fn tx(nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        })
    }

    fn db() -> GeneralizedDatabase {
        GeneralizedDatabase::new(Arc::new(Store))
    }

    fn holds_check(
        w: &WarmedTx,
        db: &GeneralizedDatabase,
        tx: &Transaction,
        header: &BlockHeader,
        same_parent_store: bool,
    ) -> bool {
        w.holds(db, tx, header, U256::one(), same_parent_store)
            .unwrap()
    }

    #[test]
    fn holds_only_where_every_read_is_unchanged() {
        let h = header();
        assert!(holds_check(&warmed(), &db(), &tx(4), &h, false));
        // Run with the nonce check off, so the nonce is checked here.
        assert!(!holds_check(&warmed(), &db(), &tx(5), &h, false));

        let mut changed_slot = db();
        changed_slot.get_account(pool()).unwrap();
        changed_slot
            .get_account_mut(pool())
            .unwrap()
            .storage
            .insert(key(), U256::from(8));
        assert!(!holds_check(&warmed(), &changed_slot, &tx(4), &h, false));

        let with_pool_balance = |balance: u64| {
            let mut db = db();
            db.get_account_mut(pool()).unwrap().info.balance = U256::from(balance);
            db
        };
        // A balance the transaction did not read exactly may differ, but not whether it is zero.
        assert!(holds_check(
            &warmed(),
            &with_pool_balance(1),
            &tx(4),
            &h,
            false
        ));
        assert!(!holds_check(
            &warmed(),
            &with_pool_balance(0),
            &tx(4),
            &h,
            false
        ));
        let mut reads = base_reads();
        reads.balances.insert(pool());
        let read_exactly = warmed_with_reads(reads);
        assert!(!holds_check(
            &read_exactly,
            &with_pool_balance(1),
            &tx(4),
            &h,
            false
        ));
        // Without a recorded balance floor, the sender's balance must match exactly.
        let mut sender_balance = db();
        sender_balance
            .get_account_mut(sender())
            .unwrap()
            .info
            .balance = U256::from(99);
        assert!(!holds_check(&warmed(), &sender_balance, &tx(4), &h, false));
    }

    /// A credit to an account whose balance the transaction did not read is applied on top of
    /// the balance execution has.
    #[test]
    fn apply_adds_a_credit_to_the_current_balance() {
        let h = header();
        let mut warmed = warmed();
        let mut credited = AccountSnapshot::of(&{
            let mut db = db();
            db.get_account(pool()).unwrap().clone()
        });
        credited.info.balance = U256::from(130);
        warmed.accounts.push(AccountWrite {
            address: pool(),
            before_balance: U256::from(100),
            before_nonce: 4,
            after: credited,
        });
        let mut db = db();
        db.get_account_mut(pool()).unwrap().info.balance = U256::from(500);

        assert!(holds_check(&warmed, &db, &tx(4), &h, false));
        warmed.apply(&mut db, coinbase(), None).unwrap();
        assert_eq!(
            db.current_accounts_state[&pool()].info.balance,
            U256::from(530)
        );
    }

    /// A non-sender account whose exact nonce the transaction did not observe (e.g. a hot wallet
    /// credited after sending an earlier tx in the same block) may have a different non-zero
    /// nonce, and `apply` preserves that current nonce instead of clobbering it.
    #[test]
    fn holds_and_apply_preserve_unobserved_recipient_nonce() {
        let h = header();
        let with_pool_nonce = |nonce: u64| {
            let mut db = db();
            db.get_account_mut(pool()).unwrap().info.nonce = nonce;
            db
        };

        // Unobserved non-zero -> non-zero nonce change holds; non-zero -> zero does not.
        assert!(holds_check(
            &warmed(),
            &with_pool_nonce(5),
            &tx(4),
            &h,
            false
        ));
        assert!(!holds_check(
            &warmed(),
            &with_pool_nonce(0),
            &tx(4),
            &h,
            false
        ));

        // Once the nonce was explicitly observed (CREATE deployer / EIP-7702 authority),
        // any nonce change invalidates reuse.
        let mut reads = base_reads();
        reads.nonces.insert(pool());
        let observed = warmed_with_reads(reads);
        assert!(!holds_check(
            &observed,
            &with_pool_nonce(5),
            &tx(4),
            &h,
            false
        ));

        // Crediting `pool()` must preserve its incremented nonce (5) while applying +30 balance.
        let mut w = warmed();
        let mut credited = snapshot(4, 130);
        credited.info.nonce = 4;
        w.accounts.push(AccountWrite {
            address: pool(),
            before_balance: U256::from(100),
            before_nonce: 4,
            after: credited,
        });
        let mut db = with_pool_nonce(5);
        db.get_account_mut(pool()).unwrap().info.balance = U256::from(500);
        assert!(holds_check(&w, &db, &tx(4), &h, false));
        w.apply(&mut db, coinbase(), None).unwrap();
        let pool_after = &db.current_accounts_state[&pool()];
        assert_eq!(pool_after.info.nonce, 5);
        assert_eq!(pool_after.info.balance, U256::from(530));
    }

    #[test]
    fn apply_writes_the_changes_and_credits_the_coinbase() {
        let h = header();
        let mut db = db();
        let warmed = warmed();
        assert!(holds_check(&warmed, &db, &tx(4), &h, false));
        let (report, _) = warmed.apply(&mut db, coinbase(), None).unwrap();

        assert_eq!(report.gas_used, 21_000);
        let sender_after = &db.current_accounts_state[&sender()];
        assert_eq!(
            (sender_after.info.nonce, sender_after.info.balance),
            (5, U256::from(90))
        );
        assert_eq!(sender_after.status, AccountStatus::Modified);
        assert_eq!(
            db.current_accounts_state[&pool()].storage[&key()],
            U256::from(6)
        );
        assert_eq!(
            db.current_accounts_state[&coinbase()].info.balance,
            U256::from(103)
        );
        // The original slot value stays the baseline the state diff compares against.
        assert_eq!(
            db.initial_accounts_state[&pool()].storage[&key()],
            U256::from(5)
        );
    }

    #[test]
    fn holds_and_apply_reuse_sender_and_pool_with_balance_floor() {
        let h = header();
        let mut r1 = base_reads();
        // Sender needed at least 20 wei upfront (spent 10) and pool needed at least 50 wei.
        r1.min_balances.insert(sender(), U256::from(20));
        r1.min_balances.insert(pool(), U256::from(50));
        r1.max_balance_increases.insert(pool(), U256::from(100));
        let w = warmed_with_reads(r1);

        // Sender credited to 250 (>= 20) and pool changed to 75 (>= 50): holds and applies -10 delta.
        let mut d = db();
        d.get_account_mut(sender()).unwrap().info.balance = U256::from(250);
        d.get_account_mut(pool()).unwrap().info.balance = U256::from(75);
        assert!(holds_check(&w, &d, &tx(4), &h, false));
        w.apply(&mut d, coinbase(), None).unwrap();
        assert_eq!(
            d.current_accounts_state[&sender()].info.balance,
            U256::from(240)
        );

        // Below sender floor (19 < 20) fails holds.
        let mut r2 = base_reads();
        r2.min_balances.insert(sender(), U256::from(20));
        let w2 = warmed_with_reads(r2);
        let mut low_sender = db();
        low_sender.get_account_mut(sender()).unwrap().info.balance = U256::from(19);
        assert!(!holds_check(&w2, &low_sender, &tx(4), &h, false));

        // Pool overflow guard (U256::MAX + 100 overflows) fails holds.
        let mut r3 = base_reads();
        r3.max_balance_increases.insert(pool(), U256::from(100));
        let w3 = warmed_with_reads(r3);
        let mut high_pool = db();
        high_pool.get_account_mut(pool()).unwrap().info.balance = U256::MAX;
        assert!(!holds_check(&w3, &high_pool, &tx(4), &h, false));

        // Exact balance observation overrides min_balances.
        let mut r4 = base_reads();
        r4.min_balances.insert(sender(), U256::from(20));
        r4.balances.insert(sender());
        let w4 = warmed_with_reads(r4);
        let mut high_sender = db();
        high_sender.get_account_mut(sender()).unwrap().info.balance = U256::from(250);
        assert!(!holds_check(&w4, &high_sender, &tx(4), &h, false));
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn capture_and_replay_coinbase_tip_eoa() {
        let h = header();
        let mut d = db();
        d.tx_reads = Some(TxReads::default());
        d.get_account(sender()).unwrap();
        d.get_account(coinbase()).unwrap();
        // Simulate an intermediate reverted credit of +500 followed by net +15 credit.
        d.observe_balance_increase(coinbase(), U256::from(600));
        d.get_account_mut(sender()).unwrap().info.balance = U256::from(85);
        d.get_account_mut(sender()).unwrap().info.nonce = 5;
        d.get_account_mut(coinbase()).unwrap().info.balance = U256::from(115);
        let report = warmed().report;
        let captured = WarmedTx::capture(
            &mut d,
            report,
            sender(),
            coinbase(),
            U256::from(100),
            true,
            None,
            CaptureProvenance::new(
                H256::zero(),
                sender(),
                h.parent_hash,
                0,
                &EVMConfig::new_from_chain_config(&ChainConfig::default(), &h),
                Some(h.compute_block_hash(&NativeCrypto)),
            ),
            &NativeCrypto,
        )
        .expect("EOA coinbase tip should be captured");
        assert_eq!(captured.coinbase_credit, U256::from(15));
        assert_eq!(
            captured.coinbase_touch,
            Some(CoinbaseTouchCheck {
                has_storage: false,
                nonce_is_zero: false,
                max_balance_increase: U256::from(500),
            })
        );

        // Reject if coinbase nonce class changes (nonzero -> zero, e.g. CREATE2 collision class).
        let mut zero_nonce_cb = db();
        zero_nonce_cb
            .get_account_mut(coinbase())
            .unwrap()
            .info
            .nonce = 0;
        assert!(!holds_check(&captured, &zero_nonce_cb, &tx(4), &h, false));

        // Reject if an intermediate reverted coinbase credit (+500) would overflow near U256::MAX
        // even though the net credit (+15) fits.
        let mut near_max_cb = db();
        near_max_cb
            .get_account_mut(coinbase())
            .unwrap()
            .info
            .balance = U256::MAX - U256::from(100);
        assert!(!holds_check(&captured, &near_max_cb, &tx(4), &h, false));

        // Replay when earlier txs already increased coinbase balance from 100 to 500.
        let mut exec_db = db();
        exec_db.get_account_mut(coinbase()).unwrap().info.balance = U256::from(500);
        assert!(holds_check(&captured, &exec_db, &tx(4), &h, false));
        captured.apply(&mut exec_db, coinbase(), None).unwrap();
        assert_eq!(
            exec_db.current_accounts_state[&coinbase()].info.balance,
            U256::from(515)
        );

        // Reject if BALANCE(coinbase) was observed.
        let mut d_obs = db();
        d_obs.tx_reads = Some(TxReads::default());
        d_obs.get_account(sender()).unwrap();
        d_obs.get_account(coinbase()).unwrap();
        d_obs.observe_balance(coinbase());
        assert!(
            WarmedTx::capture(
                &mut d_obs,
                warmed().report,
                sender(),
                coinbase(),
                U256::from(100),
                true,
                None,
                CaptureProvenance::new(
                    H256::zero(),
                    sender(),
                    h.parent_hash,
                    0,
                    &EVMConfig::new_from_chain_config(&ChainConfig::default(), &h),
                    Some(h.hash()),
                ),
                &NativeCrypto,
            )
            .is_none()
        );
    }

    #[test]
    fn holds_is_read_only_and_skips_store_for_untouched_parent_state() {
        use ethrex_levm::db::Database;
        struct CountingStore {
            acct_reads: AtomicUsize,
            slot_reads: AtomicUsize,
        }

        impl Database for CountingStore {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                self.acct_reads.fetch_add(1, Ordering::Relaxed);
                Store.get_account_state(addr)
            }
            fn get_storage_value(&self, addr: Address, k: H256) -> Result<U256, DatabaseError> {
                self.slot_reads.fetch_add(1, Ordering::Relaxed);
                Store.get_storage_value(addr, k)
            }
            fn get_block_hash(&self, n: u64) -> Result<H256, DatabaseError> {
                Store.get_block_hash(n)
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Store.get_chain_config()
            }
            fn get_account_code(&self, h: H256) -> Result<Code, DatabaseError> {
                Store.get_account_code(h)
            }
            fn get_code_metadata(&self, h: H256) -> Result<CodeMetadata, DatabaseError> {
                Store.get_code_metadata(h)
            }
        }

        let h = header();
        let store = Arc::new(CountingStore {
            acct_reads: AtomicUsize::new(0),
            slot_reads: AtomicUsize::new(0),
        });
        let store_dyn: Arc<dyn Database> = store.clone();
        let mut db = GeneralizedDatabase::new(store_dyn.clone());

        let mut w = warmed();
        w.base_is_parent_store = true;
        w.base_parent_store = Some(WeakStoreRef::new(&store_dyn));
        // Same parent store + untouched DB: zero store reads and zero DB cache pollution.
        assert!(holds_check(&w, &db, &tx(4), &h, true));
        assert_eq!(store.acct_reads.load(Ordering::Relaxed), 0);
        assert_eq!(store.slot_reads.load(Ordering::Relaxed), 0);
        assert!(db.current_accounts_state.is_empty());
        assert!(db.initial_accounts_state.is_empty());

        // Applying after read-only `holds()` still populates `initial_accounts_state` baselines
        // so `get_state_transitions_tx()` emits exact diffs without error.
        w.apply(&mut db, coinbase(), None).unwrap();
        let updates = db.get_state_transitions_tx().unwrap();
        let pool_update = updates.iter().find(|u| u.address == pool()).unwrap();
        assert_eq!(pool_update.added_storage.get(&key()), Some(&U256::from(6)));

        // After flush drained `current_accounts_state` into `initial_accounts_state`, a second
        // Wave-1 tx expecting slot == 5 MUST still detect the committed value (6) in `initial`!
        let mut w_stale = warmed();
        w_stale.base_is_parent_store = true;
        w_stale.base_parent_store = Some(WeakStoreRef::new(&store_dyn));
        let reads_before = store.slot_reads.load(Ordering::Relaxed);
        assert!(!holds_check(&w_stale, &db, &tx(4), &h, true));
        assert_eq!(store.slot_reads.load(Ordering::Relaxed), reads_before);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn prewarm_warmed_tx_soundness_guards_env_and_eip3651_coinbase() {
        let prewarm_header = header();
        let chain_config = ChainConfig::default();
        let evm_cfg = EVMConfig::new_from_chain_config(&chain_config, &prewarm_header);
        let blob_fee = get_base_fee_per_blob_gas(prewarm_header.excess_blob_gas, &evm_cfg).unwrap();
        let env = PrewarmHeaderEnv::from_header(&prewarm_header, blob_fee);
        let new_builder = Address::repeat_byte(9);

        let make_prewarmed = |env_reads: BlockEnvReads| {
            let mut w = warmed();
            w.env_reads = env_reads;
            w.prewarm_env = Some(env);
            w
        };

        // 1. Different block coinbase succeeds when tx never touched either coinbase,
        // and credits the real block's coinbase (`new_builder`) on `apply`.
        let mut real_header = prewarm_header.clone();
        real_header.coinbase = new_builder;
        real_header.prev_randao = H256::repeat_byte(0xbb);
        let w = make_prewarmed(BlockEnvReads::default());
        let mut d = db();
        assert!(w.holds(&d, &tx(4), &real_header, blob_fee, false).unwrap());
        w.apply(&mut d, new_builder, None).unwrap();
        assert_eq!(
            d.current_accounts_state[&new_builder].info.balance,
            U256::from(103)
        );
        assert!(!d.current_accounts_state.contains_key(&coinbase()));

        // 2. Rejects when tx executed COINBASE and builder differs; accepts when builder matches.
        let w_cb = make_prewarmed(BlockEnvReads {
            used_coinbase: true,
            ..Default::default()
        });
        assert!(
            !w_cb
                .holds(&db(), &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );
        assert!(
            w_cb.holds(&db(), &tx(4), &prewarm_header, blob_fee, false)
                .unwrap()
        );

        // 3. Rejects when tx touched prewarm coinbase (`coinbase_touch.is_some()`) and builder differs.
        let mut w_touch = make_prewarmed(BlockEnvReads::default());
        w_touch.coinbase_touch = Some(CoinbaseTouchCheck {
            has_storage: false,
            nonce_is_zero: false,
            max_balance_increase: U256::from(10),
        });
        assert!(
            !w_touch
                .holds(&db(), &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );

        // 4. Rejects when real block coinbase was in `account_reads` (e.g. `pool()`)
        // or triggered a cold-access OOG check (EIP-3651 cold-vs-warm soundness).
        let mut pool_builder = prewarm_header.clone();
        pool_builder.coinbase = pool();
        assert!(
            !make_prewarmed(BlockEnvReads::default())
                .holds(&db(), &tx(4), &pool_builder, blob_fee, false)
                .unwrap()
        );
        let mut w_cold_oog = make_prewarmed(BlockEnvReads::default());
        w_cold_oog.cold_checked_addresses.push(new_builder);
        assert!(
            !w_cold_oog
                .holds(&db(), &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );

        // 5. Rejects when live `header.coinbase` would overflow or is non-existent with 0 credit.
        let mut overflow_db = db();
        overflow_db
            .get_account_mut(new_builder)
            .unwrap()
            .info
            .balance = U256::MAX;
        assert!(
            !make_prewarmed(BlockEnvReads::default())
                .holds(&overflow_db, &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );
        let mut w_zero_credit = make_prewarmed(BlockEnvReads::default());
        w_zero_credit.coinbase_credit = U256::zero();
        let mut nonexist_db = db();
        nonexist_db.get_account_mut(new_builder).unwrap().exists = false;
        assert!(
            !w_zero_credit
                .holds(&nonexist_db, &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );

        // 6. Rejects dynamic block-env mismatches when observed: TIMESTAMP, PREVRANDAO, GASLIMIT.
        let w_ts = make_prewarmed(BlockEnvReads {
            used_timestamp: true,
            ..Default::default()
        });
        assert!(
            w_ts.holds(&db(), &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );
        let mut missed_slot = real_header.clone();
        missed_slot.timestamp += 12;
        assert!(
            !w_ts
                .holds(&db(), &tx(4), &missed_slot, blob_fee, false)
                .unwrap()
        );

        let w_rand = make_prewarmed(BlockEnvReads {
            used_prevrandao: true,
            ..Default::default()
        });
        assert!(
            !w_rand
                .holds(&db(), &tx(4), &real_header, blob_fee, false)
                .unwrap()
        );
        assert!(
            w_rand
                .holds(&db(), &tx(4), &prewarm_header, blob_fee, false)
                .unwrap()
        );

        let w_gl = make_prewarmed(BlockEnvReads {
            used_gaslimit: true,
            ..Default::default()
        });
        let mut diff_gl = real_header.clone();
        diff_gl.gas_limit += 100_000;
        assert!(
            !w_gl
                .holds(&db(), &tx(4), &diff_gl, blob_fee, false)
                .unwrap()
        );

        // 7. Rejects deterministic header mismatches (`base_fee_per_gas`, effective
        // `base_blob_fee_per_gas` across custom BPO schedules, `tx.gas_limit() > header.gas_limit`).
        let mut diff_bf = real_header.clone();
        diff_bf.base_fee_per_gas = Some(2_000_000_000);
        assert!(
            !make_prewarmed(BlockEnvReads::default())
                .holds(&db(), &tx(4), &diff_bf, blob_fee, false)
                .unwrap()
        );
        assert!(
            !make_prewarmed(BlockEnvReads::default())
                .holds(&db(), &tx(4), &real_header, blob_fee + U256::from(1), false)
                .unwrap()
        );
        let mut tiny_gl = real_header.clone();
        tiny_gl.gas_limit = 10_000;
        let big_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 4,
            gas_limit: 50_000,
            ..Default::default()
        });
        assert!(
            !make_prewarmed(BlockEnvReads::default())
                .holds(&db(), &big_tx, &tiny_gl, blob_fee, false)
                .unwrap()
        );

        // 8. `seed_from_prewarmed` seeds compatible txs into slot 0 and filters incompatible ones.
        let map = PrewarmedTxMap::new();
        let tx_ok = tx(4);
        let tx_bad = tx(5);
        let mut w_ok = make_prewarmed(BlockEnvReads::default());
        w_ok.provenance = CaptureProvenance::new(
            tx_ok.hash(&NativeCrypto),
            sender(),
            prewarm_header.parent_hash,
            chain_config.chain_id,
            &evm_cfg,
            None,
        );
        let mut w_bad = make_prewarmed(BlockEnvReads {
            used_prevrandao: true,
            ..Default::default()
        });
        w_bad.provenance = CaptureProvenance::new(
            tx_bad.hash(&NativeCrypto),
            sender(),
            prewarm_header.parent_hash,
            chain_config.chain_id,
            &evm_cfg,
            None,
        );
        map.insert(tx_ok.hash(&NativeCrypto), w_ok);
        map.insert(tx_bad.hash(&NativeCrypto), w_bad);
        let slots = WarmedTxs::new(2);
        let seeded = slots.seed_from_prewarmed(
            &[tx_ok, tx_bad],
            &real_header,
            &chain_config,
            &map,
            &NativeCrypto,
        );
        assert_eq!(seeded, 1);
        assert!(slots.has_warmed(0));
        assert!(!slots.has_warmed(1));
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn streaming_receipts_hasher_matches_compute_and_handles_early_drop() {
        use ethrex_common::types::compute_receipts_root_and_logs_bloom;

        // Early drop (simulating mid-block execution error) must terminate cleanly without hanging.
        {
            let mut aborted = StreamingReceiptsHasher::try_start(32).unwrap();
            // A second concurrent stream while busy must return None instead of stalling.
            assert!(StreamingReceiptsHasher::try_start(32).is_none());
            for i in 0..10usize {
                aborted.push(
                    i,
                    Receipt::new(TxType::EIP1559, true, (i as u64 + 1) * 21_000, Vec::new()),
                    None,
                );
            }
        }
        // Wait briefly for the aborted worker to release the lease.
        let mut hasher = None;
        for _ in 0..200 {
            if let Some(h) = StreamingReceiptsHasher::try_start(48) {
                hasher = Some(h);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut hasher = hasher.expect("receipts hasher lease should be released after early drop");

        // Full run matches `compute_receipts_root_and_logs_bloom` byte-for-byte.
        let mut receipts = Vec::with_capacity(48);
        for i in 0..48usize {
            let logs = if i % 2 == 0 {
                vec![Log {
                    address: Address::from_low_u64_be(i as u64 + 1),
                    topics: vec![H256::from_low_u64_be(i as u64 * 31 + 7)],
                    data: Bytes::from(vec![(i & 0xff) as u8; 32]),
                }]
            } else {
                Vec::new()
            };
            receipts.push(Receipt::new(
                TxType::EIP1559,
                i % 5 != 0,
                (i as u64 + 1) * 21_000,
                logs,
            ));
        }
        let expected = compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);

        for (idx, r) in receipts.iter().cloned().enumerate() {
            let pre = (idx % 3 == 0).then(|| bloom_from_logs(&r.logs, &NativeCrypto));
            hasher.push(idx, r, pre);
        }
        hasher.close_input();
        let (out_receipts, root, bloom) = hasher.finish().unwrap();
        assert_eq!(out_receipts, receipts);
        assert_eq!((root, bloom), expected);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn take_or_wait_waits_for_in_flight_publish_drop_and_timeout() {
        let slots = Arc::new(WarmedTxs::new(3));

        // Case 1: worker publishes after reader enters the condvar wait; take_or_wait wakes on
        // notification well before the timeout.
        let guard0 = slots.try_begin_in_flight(0).unwrap();
        let slots_reader = slots.clone();
        let reader = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let got = slots_reader
                .take_or_wait_timeout(0, std::time::Duration::from_secs(5))
                .is_some();
            (got, start.elapsed())
        });
        let wait_started = std::time::Instant::now();
        while slots.slots[0].waiters.load(Ordering::Acquire) == 0 {
            assert!(
                !reader.is_finished(),
                "reader exited before parking on condvar"
            );
            assert!(
                wait_started.elapsed() < std::time::Duration::from_secs(5),
                "timed out waiting for reader to park"
            );
            std::thread::yield_now();
        }
        guard0.finish(Some(warmed()));
        let (got, elapsed) = reader.join().unwrap();
        assert!(got);
        assert!(elapsed < std::time::Duration::from_secs(1));

        // Case 2: worker drops guard without publishing after reader enters wait; take_or_wait
        // wakes on notification well before the timeout and returns None.
        let guard1 = slots.try_begin_in_flight(1).unwrap();
        let slots_reader = slots.clone();
        let reader = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let got = slots_reader
                .take_or_wait_timeout(1, std::time::Duration::from_secs(5))
                .is_some();
            (got, start.elapsed())
        });
        let wait_started = std::time::Instant::now();
        while slots.slots[1].waiters.load(Ordering::Acquire) == 0 {
            assert!(
                !reader.is_finished(),
                "reader exited before parking on condvar"
            );
            assert!(
                wait_started.elapsed() < std::time::Duration::from_secs(5),
                "timed out waiting for reader to park"
            );
            std::thread::yield_now();
        }
        drop(guard1);
        let (got, elapsed) = reader.join().unwrap();
        assert!(!got);
        assert!(elapsed < std::time::Duration::from_secs(1));

        // Case 3: slow/unreplayable in-flight run exceeds budget; take_or_wait returns None
        // promptly instead of blocking indefinitely.
        let _guard2 = slots.try_begin_in_flight(2).unwrap();
        let res = slots.take_or_wait_timeout(2, std::time::Duration::from_millis(5));
        assert!(res.is_none());

        // Case 4: contended slot mutex never blocks Core 0 on either take_now or take_or_wait.
        {
            let _held = slots.slots[2].slot.lock().unwrap();
            assert!(slots.take_now(2).is_none());
            assert!(
                slots
                    .take_or_wait_timeout(2, std::time::Duration::from_secs(5))
                    .is_none()
            );
        }

        // Case 5: lightweight txs (< IN_FLIGHT_WAIT_MIN_GAS) never park waiting even with a
        // fresh positive block wait budget, while heavy txs scale linearly with gas and respect
        // both per-tx and block caps.
        let fresh = WarmedTxs::new(2);
        assert_eq!(
            fresh.wait_budget_ns_left.load(Ordering::Relaxed),
            1_000_000,
            "fresh block wait budget should start at 1 ms"
        );
        assert_eq!(fresh.wait_timeout_for(21_000), None);
        assert_eq!(fresh.wait_timeout_for(IN_FLIGHT_WAIT_MIN_GAS - 1), None);
        assert_eq!(
            fresh.wait_timeout_for(IN_FLIGHT_WAIT_MIN_GAS),
            Some(std::time::Duration::from_micros(750))
        );
        assert_eq!(
            fresh.wait_timeout_for(2_000_000),
            Some(std::time::Duration::from_millis(1))
        );
        assert_eq!(
            fresh.wait_timeout_for(30_000_000),
            Some(IN_FLIGHT_WAIT_MAX_BUDGET)
        );
        fresh.wait_budget_ns_left.store(250_000, Ordering::Relaxed);
        assert_eq!(
            fresh.wait_timeout_for(8_000_000),
            Some(std::time::Duration::from_micros(250))
        );
        fresh.wait_budget_ns_left.store(0, Ordering::Relaxed);
        assert_eq!(fresh.wait_timeout_for(8_000_000), None);

        // Case 5b: a full 1 ms timeout on one slot exhausts the shared 1 ms block budget so a
        // second eligible slot in the same block never parks on its condvar.
        let shared = WarmedTxs::new(2);
        let _guard_s0 = shared.try_begin_in_flight(0).unwrap();
        let _guard_s1 = shared.try_begin_in_flight(1).unwrap();
        {
            let past = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(10))
                .unwrap_or_else(std::time::Instant::now);
            shared.slots[0].slot.lock().unwrap().in_flight_started = Some(past);
            shared.slots[1].slot.lock().unwrap().in_flight_started = Some(past);
        }
        assert!(shared.take_or_wait(0, 8_000_000).is_none());
        assert!(shared.slots[0].waiters.load(Ordering::Acquire) >= 1);
        assert_eq!(shared.wait_budget_ns_left.load(Ordering::Relaxed), 0);
        assert_eq!(shared.wait_timeout_for(8_000_000), None);
        assert!(shared.take_or_wait(1, 8_000_000).is_none());
        assert_eq!(shared.slots[1].waiters.load(Ordering::Acquire), 0);

        // Case 6: freshly-started in-flight slot (< IN_FLIGHT_MIN_ELAPSED) bails out immediately
        // without blocking Core 0 or consuming block wait budget. Pin `in_flight_started` ahead
        // of `Instant::now()` so `saturating_duration_since` is deterministically zero even under
        // scheduler jitter.
        let fresh_slots = WarmedTxs::new(1);
        let _guard_new = fresh_slots.try_begin_in_flight(0).unwrap();
        {
            let mut slot = fresh_slots.slots[0].slot.lock().unwrap();
            slot.in_flight_started =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        }
        let before_budget = fresh_slots.wait_budget_ns_left.load(Ordering::Relaxed);
        assert!(fresh_slots.take_or_wait(0, 8_000_000).is_none());
        assert_eq!(fresh_slots.slots[0].waiters.load(Ordering::Acquire), 0);
        assert_eq!(
            fresh_slots.wait_budget_ns_left.load(Ordering::Relaxed),
            before_budget
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn overlay_db_and_stale_claim_are_versioned_and_torn_free() {
        let slots = WarmedTxs::new(2);
        slots.put(1, warmed());
        let base: Arc<dyn Database> = Arc::new(Store);

        // Commit 1 writes pool slot to 42; slot 1 (which read 5) becomes stale.
        slots
            .overlay
            .publish(&[], &[((pool(), key()), U256::from(42))], &[]);
        assert_eq!(slots.overlay.commit_id.load(Ordering::Acquire), 1);

        // Commit 2 writes pool slot to 99; a snapshot pinned to cid=1 must still read 42!
        slots
            .overlay
            .publish(&[], &[((pool(), key()), U256::from(99))], &[]);
        let view1 = OverlayDb::new(base.clone(), slots.overlay.clone(), 1);
        let view2 = OverlayDb::new(base.clone(), slots.overlay.clone(), 2);
        assert_eq!(
            view1.get_storage_value(pool(), key()).unwrap(),
            U256::from(42)
        );
        assert_eq!(
            view2.get_storage_value(pool(), key()).unwrap(),
            U256::from(99)
        );

        // Commit 3 destroys `pool()` (clearing storage), then Commit 4 publishes a subsequent
        // `DestroyedModified` snapshot (e.g. credited after selfdestruct). A snapshot pinned to
        // cid=3 MUST still observe the cid=3 clear (returning 0, not pre-destruction 99!).
        let destroyed_acct = OverlayAccount {
            nonce: 0,
            balance: U256::zero(),
            code_hash: *EMPTY_KECCAK_HASH,
            has_storage: false,
            exists: false,
            destroyed: true,
        };
        slots.overlay.publish(&[(pool(), destroyed_acct)], &[], &[]);
        let mut destroyed_credited = destroyed_acct;
        destroyed_credited.balance = U256::from(1);
        slots
            .overlay
            .publish(&[(pool(), destroyed_credited)], &[], &[]);
        let view3 = OverlayDb::new(base.clone(), slots.overlay.clone(), 3);
        assert_eq!(
            view3.get_storage_value(pool(), key()).unwrap(),
            U256::zero()
        );

        // `try_claim_stale` claims slot 1 once at cid=2, marks it in_flight, and returns None
        // if another worker tries concurrently.
        let guard = slots
            .try_claim_stale(
                1,
                2,
                sender(),
                0,
                base.as_ref(),
                coinbase(),
                MAX_CONFLICT_REWARMS,
            )
            .expect("stale slot should be claimed");
        assert!(
            slots
                .try_claim_stale(
                    1,
                    2,
                    sender(),
                    0,
                    base.as_ref(),
                    coinbase(),
                    MAX_CONFLICT_REWARMS
                )
                .is_none()
        );
        guard.finish(Some(warmed()));
        // Already checked at cid=2 so should not re-claim until cid advances to 3.
        assert!(
            slots
                .try_claim_stale(
                    1,
                    2,
                    sender(),
                    0,
                    base.as_ref(),
                    coinbase(),
                    MAX_CONFLICT_REWARMS
                )
                .is_none()
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn read_ahead_prioritizes_core0_and_enforces_wave1_reserves() {
        let slots = WarmedTxs::new(32);
        let ra = &slots.read_ahead;
        ra.set_gas(30_000_000);

        // Wave-1 posts tx 10 while Core-0 arms & posts tx 0 (16 cold reads).
        ra.post_wave1(10);
        ra.arm(0);
        for _ in 0..READ_AHEAD_AFTER_COLD_READS {
            ra.count_store_read(true, true, true);
        }

        // Core-0 post MUST be drained strictly before Wave-1 post.
        let (pos0, w1_guard0) = ra.take_posted().expect("core0 post");
        assert_eq!(pos0, 0);
        assert!(w1_guard0.is_none());

        // Next take drains Wave-1 post and holds wave1_in_flight=true so a 2nd Wave-1 post
        // cannot occupy the 2nd read-ahead thread.
        let (pos1, w1_guard1) = ra.take_posted().expect("wave1 post");
        assert_eq!(pos1, 10);
        assert!(w1_guard1.is_some());

        ra.post_wave1(12);
        assert!(!ra.has_takeable_post());
        assert!(ra.take_posted().is_none());

        // Dropping the Wave-1 guard makes the next Wave-1 post takeable.
        drop(w1_guard1);
        assert!(ra.has_takeable_post());
        let (pos2, w1_guard2) = ra.take_posted().expect("second wave1 post");
        assert_eq!(pos2, 12);
        drop(w1_guard2);

        // Wave-1 gas & slot budgets are completely independent from Core 0's so a Wave-1
        // reservation can never cause a Core-0 read-ahead to be rejected.
        assert!(ra.take_gas(true, 20_000_000).is_none()); // Wave-1 has 15M
        let g_w1 = ra.take_gas(true, 10_000_000).expect("within wave1 budget");
        let g_c0 = ra
            .take_gas(false, 25_000_000)
            .expect("core0 unaffected by wave1");
        drop(g_w1); // simulates panic/unwind: full 10M counted as used
        g_c0.settle(5_000_000);
        assert_eq!(ra.stats.gas_used.load(Ordering::Relaxed), 15_000_000);
        assert_eq!(ra.wave1_gas_left.load(Ordering::Acquire), 5_000_000);
        assert_eq!(ra.gas_left.load(Ordering::Acquire), 25_000_000);

        let granted_w1 = ra.claim_slots(true, MAX_READ_AHEAD_SLOTS);
        assert_eq!(granted_w1, MAX_READ_AHEAD_SLOTS / 2);
        let granted_c0 = ra.claim_slots(false, MAX_READ_AHEAD_SLOTS);
        assert_eq!(granted_c0, MAX_READ_AHEAD_SLOTS);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn warming_pool_thread_budgets_are_bounded() {
        assert_eq!(bal_warm_pool_threads(2), 4);
        assert_eq!(bal_warm_pool_threads(12), 12);
        assert_eq!(bal_warm_pool_threads(32), 16);

        assert_eq!(wave2_pool_threads(4), 1);
        assert_eq!(wave2_pool_threads(12), 2);
        assert_eq!(wave2_pool_threads(32), 3);

        assert_eq!(background_io_threads(4), 2);
        assert_eq!(background_io_threads(12), 3);
        assert_eq!(background_io_threads(32), 4);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn nested_in_place_scope_keeps_global_rayon_pool() {
        let small = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .thread_name(|i| format!("test-wave2-small-{i}"))
            .build()
            .expect("small pool");
        let caller_tid = std::thread::current().id();
        let small_worker_tid: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
        let small_worker_name: Mutex<Option<String>> = Mutex::new(None);
        let global_worker_tid: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
        let global_worker_name: Mutex<Option<String>> = Mutex::new(None);
        let global_pool_threads = AtomicUsize::new(0);
        let expected_global = rayon::current_num_threads();

        small.in_place_scope(|scope| {
            let small_tid_ref = &small_worker_tid;
            let small_name_ref = &small_worker_name;
            scope.spawn(move |_| {
                *small_tid_ref.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(std::thread::current().id());
                *small_name_ref
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) =
                    std::thread::current().name().map(str::to_owned);
            });
            // Inside `in_place_scope`, the calling thread is NOT a worker of `small`, so
            // `rayon::scope` must still dispatch onto the global Rayon pool (distinct thread/pool).
            assert_eq!(std::thread::current().id(), caller_tid);
            assert!(small.current_thread_index().is_none());
            let global_tid_ref = &global_worker_tid;
            let global_name_ref = &global_worker_name;
            let global_threads_ref = &global_pool_threads;
            rayon::scope(|gscope| {
                gscope.spawn(move |_| {
                    assert!(rayon::current_thread_index().is_some());
                    global_threads_ref.store(rayon::current_num_threads(), Ordering::Release);
                    *global_tid_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) =
                        Some(std::thread::current().id());
                    *global_name_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) =
                        std::thread::current().name().map(str::to_owned);
                });
            });
        });

        let small_tid = small_worker_tid
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("small pool worker ran");
        let small_name = small_worker_name
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_default();
        let global_tid = global_worker_tid
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("global pool worker ran");
        let global_name = global_worker_name
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_default();

        assert_eq!(small_name, "test-wave2-small-0");
        assert_ne!(small_tid, caller_tid);
        assert_ne!(global_tid, small_tid);
        assert_ne!(global_name, small_name);
        assert_eq!(global_pool_threads.load(Ordering::Acquire), expected_global);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn wave2_rewarm_pool_lease_enforces_exclusivity_and_contains_double_panics() {
        // Bounded one-shot signal so a regression in lane startup or cancellation fails fast
        // instead of hanging CI on an unbounded barrier.
        struct BoundedSignal {
            ready: Mutex<bool>,
            cvar: std::sync::Condvar,
        }
        impl BoundedSignal {
            fn new() -> Self {
                Self {
                    ready: Mutex::new(false),
                    cvar: std::sync::Condvar::new(),
                }
            }
            fn signal(&self) {
                let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
                *ready = true;
                self.cvar.notify_all();
            }
            fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
                let deadline = std::time::Instant::now() + timeout;
                let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
                while !*ready {
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        return false;
                    };
                    let (guard, _) = self
                        .cvar
                        .wait_timeout(ready, rem)
                        .unwrap_or_else(PoisonError::into_inner);
                    ready = guard;
                }
                true
            }
        }

        // Isolated lease flag and dedicated pool eliminate races with parallel tests.
        static TEST_LEASE: AtomicBool = AtomicBool::new(false);
        static TEST_POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .thread_name(|i| format!("test-wave2-lease-{i}"))
                .build()
                .expect("test wave2 pool")
        });

        #[derive(Debug)]
        struct ExpectedWave1Panic;

        struct ChainedPanickingDrop(u8);
        impl Drop for ChainedPanickingDrop {
            fn drop(&mut self) {
                if self.0 > 0 {
                    std::panic::panic_any(ChainedPanickingDrop(self.0 - 1));
                }
            }
        }

        let timeout = std::time::Duration::from_secs(5);

        // 1. Exclusivity while a lane is actively held (all waits bounded).
        let lane_entered = BoundedSignal::new();
        let release_lane = BoundedSignal::new();
        let lane_entered_ok = AtomicBool::new(false);
        let lane_done = AtomicBool::new(false);
        let second_rejected = AtomicBool::new(false);
        let (p, lease) = try_acquire_pool_lease(&TEST_LEASE, pool).expect("initial lease");
        assert!(try_acquire_pool_lease(&TEST_LEASE, pool).is_none());
        run_in_place_scope_contained(
            p,
            1,
            |_| {
                lane_entered.signal();
                lane_done.store(release_lane.wait_timeout(timeout), Ordering::Release);
            },
            || {
                lane_entered_ok.store(lane_entered.wait_timeout(timeout), Ordering::Release);
                second_rejected.store(
                    try_acquire_pool_lease(&TEST_LEASE, pool).is_none(),
                    Ordering::Release,
                );
                release_lane.signal();
            },
            || release_lane.signal(),
        );
        assert!(lane_entered_ok.load(Ordering::Acquire));
        assert!(second_rejected.load(Ordering::Acquire));
        assert!(lane_done.load(Ordering::Acquire));
        drop(lease);

        // 2. Simultaneous Wave-2 panicking-drop payload + Wave-1 panic (all waits bounded):
        //    - Lane 0 panics with a chained panicking-drop payload.
        //    - Lane 1 waits until cancellation from `on_body_panic` and records completion.
        //    - Body panics with `ExpectedWave1Panic`.
        //    All lanes MUST finish joining before unwind escapes and before the lease releases,
        //    and the caller MUST observe the exact `ExpectedWave1Panic` payload.
        let lane0_ready = BoundedSignal::new();
        let lane1_ready = BoundedSignal::new();
        let cancel_signal = BoundedSignal::new();
        let lane1_saw_cancel = AtomicBool::new(false);
        let lane1_finished = AtomicBool::new(false);
        let lease_held_when_lane1_finished = AtomicBool::new(false);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (p, _lease) =
                try_acquire_pool_lease(&TEST_LEASE, pool).expect("lease before panic");
            assert!(try_acquire_pool_lease(&TEST_LEASE, pool).is_none());
            run_in_place_scope_contained(
                p,
                2,
                |lane| {
                    if lane == 0 {
                        lane0_ready.signal();
                        std::panic::panic_any(ChainedPanickingDrop(3));
                    } else {
                        lane1_ready.signal();
                        lane1_saw_cancel
                            .store(cancel_signal.wait_timeout(timeout), Ordering::Release);
                        lease_held_when_lane1_finished
                            .store(TEST_LEASE.load(Ordering::Acquire), Ordering::Release);
                        lane1_finished.store(true, Ordering::Release);
                    }
                },
                || {
                    assert!(lane0_ready.wait_timeout(timeout), "lane 0 did not start");
                    assert!(lane1_ready.wait_timeout(timeout), "lane 1 did not start");
                    std::panic::panic_any(ExpectedWave1Panic);
                },
                || cancel_signal.signal(),
            );
        }));

        let payload = result.expect_err("ExpectedWave1Panic should propagate");
        assert!(
            payload.downcast_ref::<ExpectedWave1Panic>().is_some(),
            "wrong panic payload propagated"
        );
        assert!(
            lane1_saw_cancel.load(Ordering::Acquire),
            "on_body_panic did not signal cancellation to lane 1"
        );
        assert!(
            lane1_finished.load(Ordering::Acquire),
            "scope returned before lane 1 finished"
        );
        assert!(
            lease_held_when_lane1_finished.load(Ordering::Acquire),
            "lease released before lane 1 finished"
        );
        // Lease must be cleanly re-acquirable after unwind.
        let (_p, lease_after) =
            try_acquire_pool_lease(&TEST_LEASE, pool).expect("reacquire after unwind");
        drop(lease_after);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn cold_store_classifier_recovers_and_resists_single_block_outliers() {
        let classifier = ColdStoreClassifier::new();
        // Cold start begins in cold mode.
        assert!(classifier.is_cold());

        // Cache-only warm probes (zero misses with observed reads) decay cold-start back to warm.
        for block in 1..=8 {
            let sampler = classifier.block_sampler(block);
            for _ in 0..8 {
                sampler.record_warm_probe(16);
            }
            sampler.finish();
        }
        assert!(
            !classifier.is_cold(),
            "warm cache-hit probes must recover from cold start"
        );
        assert!(classifier.disk_share_ppm() <= COLD_STORE_SHARE_PPM);

        // Drain EWMA close to zero, then simulate one noisy outlier block hitting slow batches.
        for block in 9..=20 {
            let sampler = classifier.block_sampler(block);
            for _ in 0..8 {
                sampler.record_warm_probe(16);
            }
            sampler.finish();
        }
        let noisy = classifier.block_sampler(21);
        for _ in 0..10 {
            noisy.record_batch(std::time::Duration::from_millis(5), 32);
        }
        noisy.finish();
        assert!(
            !classifier.is_cold(),
            "a single noisy block must not re-enter cold mode"
        );

        // A warm-only follow-up block (even with a single 4-step probe leaving EWMA > 250k)
        // must NOT count as a second cold-evidence block and clears prior single-block evidence.
        let follow = classifier.block_sampler(22);
        follow.record_warm_probe(4);
        follow.finish();
        assert!(
            !classifier.is_cold(),
            "a warm-only follow-up block must not trip cold re-entry"
        );
        // Drain back down before testing sustained cold blocks.
        for block in 23..=30 {
            let warm_blk = classifier.block_sampler(block);
            for _ in 0..8 {
                warm_blk.record_warm_probe(16);
            }
            warm_blk.finish();
        }
        assert!(!classifier.is_cold());

        // Sustained cold reads across distinct blocks DO re-enter cold mode even when static
        // prefetch reports fast warm account batches in the same block (separate quotas).
        for block in 31..=35 {
            let cold_blk = classifier.block_sampler(block);
            for _ in 0..8 {
                cold_blk.record_static_batch(std::time::Duration::from_micros(5), 32);
            }
            for _ in 0..10 {
                cold_blk.record_batch(std::time::Duration::from_millis(5), 32);
            }
            cold_blk.finish();
        }
        assert!(
            classifier.is_cold(),
            "sustained cold reads across distinct blocks must re-enter cold mode"
        );

        // Even when a lightweight probe hits cache, Core-0's reserved execution-read quota
        // still records sustained cold execution reads on unprobed transactions.
        let exec_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = exec_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!exec_cls.is_cold());
        for block in 21..=45 {
            let s = exec_cls.block_sampler(block);
            s.record_warm_probe(2);
            s.record_execution_reads(16, 16);
            s.finish();
        }
        assert!(
            exec_cls.is_cold(),
            "sustained cold Core-0 reads must re-enter cold mode despite cached probes"
        );

        // Early fast discovery batches cannot exhaust the discovery quota and hide later cold
        // batches in the same block: whole-block proportional sampling still re-enters cold mode.
        let late_cold_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = late_cold_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!late_cold_cls.is_cold());
        for block in 21..=26 {
            let s = late_cold_cls.block_sampler(block);
            // 3 fast batches (= 12 weight) followed by 9 slow disk batches (= 36 weight -> 75% disk).
            for _ in 0..3 {
                s.record_batch(std::time::Duration::from_micros(5), 16);
            }
            for _ in 0..9 {
                s.record_batch(std::time::Duration::from_millis(5), 16);
            }
            s.finish();
        }
        assert!(
            late_cold_cls.is_cold(),
            "later disk batches after early fast batches must still drive cold re-entry"
        );

        // Even below `MIN_EXECUTION_READS` (e.g. 7/7 disk reads) or below the 25% execution ratio
        // (e.g. 2/20 disk reads), any Core-0 disk read suppresses deferred zero-miss cache-hit votes.
        let low_count_cls = ColdStoreClassifier::new();
        let start_ppm = low_count_cls.disk_share_ppm();
        let s = low_count_cls.block_sampler(1);
        s.record_warm_probe(16);
        s.record_execution_reads(7, 7);
        s.finish();
        assert_eq!(
            low_count_cls.disk_share_ppm(),
            start_ppm,
            "sub-threshold Core-0 disk reads must still suppress deferred zero-miss warm steps"
        );

        let low_ratio_cls = ColdStoreClassifier::new();
        let s1 = low_ratio_cls.block_sampler(1);
        s1.record_execution_reads(2, 20);
        s1.finish();
        let exec_only_ppm = low_ratio_cls.disk_share_ppm();

        let low_ratio_with_probe_cls = ColdStoreClassifier::new();
        let s2 = low_ratio_with_probe_cls.block_sampler(1);
        s2.record_warm_probe(16);
        s2.record_execution_reads(2, 20);
        s2.finish();
        assert_eq!(
            low_ratio_with_probe_cls.disk_share_ppm(),
            exec_only_ppm,
            "Core-0 disk reads below 25% must still suppress deferred zero-miss warm steps"
        );

        // Even when fast timed discovery batches fill all 12 discovery steps, sustained cold
        // Core-0 execution reads must still re-enter cold mode (never trapped at 4 / 16 = 250k ppm)
        // WITHOUT letting the 12 warm discovery steps amplify the cold update past 4 steps/block.
        let exec_vs_batches_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = exec_vs_batches_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!exec_vs_batches_cls.is_cold());
        let exec_only_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = exec_only_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        let s_mixed = exec_vs_batches_cls.block_sampler(21);
        for _ in 0..4 {
            s_mixed.record_batch(std::time::Duration::from_micros(5), 16);
        }
        s_mixed.record_execution_reads(16, 16);
        s_mixed.finish();
        let s_exec = exec_only_cls.block_sampler(21);
        s_exec.record_execution_reads(16, 16);
        s_exec.finish();
        assert_eq!(
            exec_vs_batches_cls.disk_share_ppm(),
            exec_only_cls.disk_share_ppm(),
            "warm discovery samples must not amplify a cold Core-0 execution override beyond its step budget"
        );
        for block in 22..=32 {
            let s = exec_vs_batches_cls.block_sampler(block);
            for _ in 0..4 {
                s.record_batch(std::time::Duration::from_micros(5), 16);
            }
            s.record_execution_reads(16, 16);
            s.finish();
        }
        assert!(
            exec_vs_batches_cls.is_cold(),
            "sustained cold Core-0 reads must re-enter cold mode despite fast timed discovery batches"
        );

        // Monotonic rounding toward the target must converge cleanly on both sides of the
        // 250,000 ppm cutoff (no integer-truncation dead band).
        let boundary_down = ColdStoreClassifier::new();
        for block in 1..=80 {
            boundary_down.commit_block(block, COLD_STORE_SHARE_PPM, 12, 0, 12);
        }
        assert!(
            !boundary_down.is_cold(),
            "sustained 250,000 ppm target from cold must reach <= 250,000 and exit cold mode"
        );

        let boundary_up = ColdStoreClassifier::new();
        for block in 1..=30 {
            boundary_up.commit_block(block, 0, 12, 0, 12);
        }
        assert!(!boundary_up.is_cold());
        for block in 31..=120 {
            boundary_up.commit_block(block, COLD_STORE_SHARE_PPM + 25, 12, 3, 9);
        }
        assert!(
            boundary_up.is_cold(),
            "sustained 250,025 ppm target from warm must cross > 250,000 and re-enter cold mode"
        );

        // Even when Core 0 makes < 8 reads and no discovery batches run (e.g. all units exceed
        // `WARM_PROBE_MAX_GAS`), sustained cold ordinary Wave-1 reads still re-enter cold mode.
        let wave1_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = wave1_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!wave1_cls.is_cold());
        for block in 21..=30 {
            let s = wave1_cls.block_sampler(block);
            s.record_execution_reads(0, 3);
            s.record_wave1_reads(16, 16);
            s.finish();
        }
        assert!(
            wave1_cls.is_cold(),
            "sustained cold ordinary Wave-1 reads must re-enter cold mode even when Core 0 has < 8 reads"
        );

        // A block filling all four sources (12 + 8 + 4 + 4 = 28) must still be capped at
        // `MAX_CLASSIFIER_STEPS_PER_BLOCK` (24) EWMA steps.
        let capped_cls = ColdStoreClassifier::new();
        let s = capped_cls.block_sampler(1);
        for _ in 0..4 {
            s.record_batch(std::time::Duration::from_micros(5), 16);
            s.record_static_batch(std::time::Duration::from_micros(5), 16);
        }
        s.record_execution_reads(0, 16);
        s.record_wave1_reads(0, 16);
        s.finish();

        let ref_cls = ColdStoreClassifier::new();
        ref_cls.commit_block(
            1,
            0,
            MAX_CLASSIFIER_STEPS_PER_BLOCK,
            0,
            MAX_CLASSIFIER_STEPS_PER_BLOCK,
        );
        assert_eq!(
            capped_cls.disk_share_ppm(),
            ref_cls.disk_share_ppm(),
            "combined four-source block update must never exceed MAX_CLASSIFIER_STEPS_PER_BLOCK"
        );

        // A warm-leaning follow-up block (effective target <= 250k ppm) with one slow discovery
        // key must NOT advance the cold-reentry streak even if the decaying EWMA is still > 250k.
        let mixed_follow_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = mixed_follow_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!mixed_follow_cls.is_cold());
        // Push EWMA above 250k on block 21 (first cold-evidence block).
        mixed_follow_cls.commit_block(21, 1_000_000, 24, 24, 0);
        assert!(mixed_follow_cls.disk_share_ppm() > COLD_STORE_SHARE_PPM);
        assert!(!mixed_follow_cls.is_cold());
        // Block 22 has 1 slow discovery key (weight 1 -> disc_disk_steps=1) plus 8 warm exec+wave1
        // steps -> effective target = 1/9 = 111k ppm <= 250k; must NOT re-enter cold mode.
        let s22 = mixed_follow_cls.block_sampler(22);
        s22.record_batch(std::time::Duration::from_millis(5), 1);
        s22.record_execution_reads(0, 16);
        s22.record_wave1_reads(0, 16);
        s22.finish();
        assert!(
            !mixed_follow_cls.is_cold(),
            "a warm-leaning follow-up block (target <= 250k ppm) must not trip cold re-entry"
        );

        // When discovery batches are already cold enough to put `weighted_ppm > 250k`, colder
        // Core-0 reads must NEVER slow down cold recovery compared to warm Core-0 reads.
        let both_cold = ColdStoreClassifier::new();
        let warm_exec = ColdStoreClassifier::new();
        for cls in [&both_cold, &warm_exec] {
            for block in 1..=20 {
                let s = cls.block_sampler(block);
                for _ in 0..8 {
                    s.record_warm_probe(16);
                }
                s.finish();
            }
        }
        let s_both = both_cold.block_sampler(21);
        for _ in 0..3 {
            s_both.record_batch(std::time::Duration::from_millis(5), 16);
        }
        s_both.record_batch(std::time::Duration::from_micros(5), 16);
        s_both.record_execution_reads(16, 16);
        s_both.finish();

        let s_warm_exec = warm_exec.block_sampler(21);
        for _ in 0..3 {
            s_warm_exec.record_batch(std::time::Duration::from_millis(5), 16);
        }
        s_warm_exec.record_batch(std::time::Duration::from_micros(5), 16);
        s_warm_exec.record_execution_reads(0, 16);
        s_warm_exec.finish();

        assert!(
            both_cold.disk_share_ppm() > warm_exec.disk_share_ppm(),
            "colder Core-0 execution reads must never advance EWMA less than warm Core-0 reads"
        );

        // Sweeping Core-0 disk reads across the 250,000 ppm weighted boundary (e.g. 12/16 vs
        // 14/16 with 12 discovery steps at 6.25% disk from prior EWMA 240,000 ppm) must be
        // strictly monotonic non-decreasing with no downward jump.
        let mut prev_share = 0u64;
        for exec_disk in 0..=16u64 {
            let cls = ColdStoreClassifier::new();
            cls.disk_share_ppm.store(240_000, Ordering::Relaxed);
            cls.cold_mode.store(false, Ordering::Relaxed);
            let s = cls.block_sampler(40);
            s.record_batch(std::time::Duration::from_millis(5), 1);
            for _ in 0..3 {
                s.record_batch(std::time::Duration::from_micros(5), 5);
            }
            s.record_execution_reads(exec_disk, 16);
            s.finish();
            let next_share = cls.disk_share_ppm();
            assert!(
                next_share >= prev_share,
                "EWMA must be monotonic in Core-0 disk reads: {exec_disk}/16 gave {next_share} < {prev_share}"
            );
            prev_share = next_share;
        }

        // Sweeping Wave-1 disk reads while Core 0 is already 16/16 cold must also be monotonic
        // both below and above the Wave-1 target (no dilution when Wave-1 enters the override set).
        for initial_share in [200_000u64, 700_000u64] {
            let mut prev = 0u64;
            for wave1_disk in 0..=16u64 {
                let cls = ColdStoreClassifier::new();
                cls.disk_share_ppm.store(initial_share, Ordering::Relaxed);
                cls.cold_mode.store(false, Ordering::Relaxed);
                let s = cls.block_sampler(41);
                for _ in 0..4 {
                    s.record_batch(std::time::Duration::from_micros(5), 16);
                }
                s.record_execution_reads(16, 16);
                s.record_wave1_reads(wave1_disk, 16);
                s.finish();
                let next = cls.disk_share_ppm();
                assert!(
                    next >= prev,
                    "EWMA must be monotonic in Wave-1 disk reads (init {initial_share}): {wave1_disk}/16 gave {next} < {prev}"
                );
                prev = next;
            }
        }

        // Fixed-point batch weight scaling must preserve exact fractional ratios across the 25%
        // cutoff even when each batch is clamped to `MAX_CLASSIFIER_STEPS_PER_SAMPLE` (4):
        // persistent 2/6 (33.3%) slow trie batches must cross 250,000 ppm and re-enter cold mode.
        let ratio_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = ratio_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!ratio_cls.is_cold());
        for block in 21..=60 {
            let s = ratio_cls.block_sampler(block);
            for _ in 0..4 {
                s.record_batch_counts(
                    ethrex_common::utils::backend_read_metrics::BatchReadCounts {
                        disk: 2,
                        warm: 4,
                    },
                );
            }
            s.finish();
        }
        assert!(
            ratio_cls.is_cold(),
            "sustained 2/6 (33.3%) slow batches must preserve ratio and re-enter cold mode"
        );

        // Splitting eight slow point reads across Core 0 (4/4) and Wave 1 (4/4) with no discovery
        // batches must meet the combined eight-read minimum and re-enter cold mode.
        let split_cls = ColdStoreClassifier::new();
        for block in 1..=20 {
            let s = split_cls.block_sampler(block);
            for _ in 0..8 {
                s.record_warm_probe(16);
            }
            s.finish();
        }
        assert!(!split_cls.is_cold());
        for block in 21..=35 {
            let s = split_cls.block_sampler(block);
            s.record_execution_reads(4, 4);
            s.record_wave1_reads(4, 4);
            s.finish();
        }
        assert!(
            split_cls.is_cold(),
            "4/4 slow Core-0 reads + 4/4 slow Wave-1 reads must meet the combined 8-read minimum"
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn warm_io_channel_drains_priority_before_best_effort() {
        let ch = WarmIoChannel::new(4, 2, 1);
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let push = |label: &'static str, priority: bool| {
            let order = order.clone();
            ch.try_send(
                Box::new(move || order.lock().unwrap().push(label)),
                priority,
            )
        };

        assert!(push("be1", false));
        assert!(push("be2", false));
        // Best-effort lane is full (cap=2), but priority lane still accepts carry jobs.
        assert!(!push("be3", false));
        assert!(push("prio1", true));
        assert!(push("prio2", true));

        // Drain priority jobs first; each best-effort guard releases the active slot on drop.
        for _ in 0..4 {
            let (job, guard) = ch.recv().unwrap();
            job();
            drop(guard);
        }
        assert_eq!(*order.lock().unwrap(), vec!["prio1", "prio2", "be1", "be2"]);

        // Expired best-effort jobs occupying a full queue must be reclaimed before rejecting
        // live jobs for a newer block.
        let expired = Arc::new(AtomicBool::new(false));
        let live = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let ran = ran.clone();
            assert!(ch.try_send_with_expiry(
                Box::new(move || {
                    ran.fetch_add(1, Ordering::Relaxed);
                }),
                false,
                Some(expired.clone()),
            ));
        }
        // Full with live jobs -> rejected.
        assert!(!ch.try_send_with_expiry(Box::new(|| {}), false, Some(live.clone())));
        // Once prior block expires, new live job reclaims the stale slots and is accepted.
        expired.store(true, Ordering::Release);
        let ran_live = ran.clone();
        assert!(ch.try_send_with_expiry(
            Box::new(move || {
                ran_live.fetch_add(10, Ordering::Relaxed);
            }),
            false,
            Some(live),
        ));
        let (job, guard) = ch.recv().unwrap();
        job();
        drop(guard);
        assert_eq!(ran.load(Ordering::Relaxed), 10);
    }
}

#[cfg(all(test, feature = "rayon"))]
#[allow(clippy::unwrap_used)]
mod read_ahead_retry_tests {
    use super::*;
    use ethrex_common::types::{
        AccountState, ChainConfig, CodeMetadata, EIP1559Transaction, TxKind,
    };
    use ethrex_levm::db::CachingDatabase;
    use ethrex_levm::errors::DatabaseError;

    const SENDER: Address = Address::repeat_byte(1);
    const COINBASE: Address = Address::repeat_byte(3);
    /// For each slot `i` from 1 to [`LOOP_SLOTS`], divides the slot's low 72-bit field by the
    /// 72-bit field above it, stopping on `INVALID` when that field is zero.
    const PACKED_LOOP: Address = Address::repeat_byte(4);
    /// Reads slots 1 and 2, then stops on `INVALID` whatever they hold.
    const ALWAYS_INVALID: Address = Address::repeat_byte(5);
    /// Reverts unless slot 0 is set.
    const GUARDED: Address = Address::repeat_byte(6);
    /// Stops on `INVALID` unless slot 1 is set, then hashes 512 bytes starting with slot 1's
    /// value with the SHA-256 precompile.
    const HASHES_SLOT: Address = Address::repeat_byte(7);
    /// Stops on `INVALID` unless slot 1 is set, then clears slot 1.
    const CLEARS_SLOT: Address = Address::repeat_byte(8);
    /// The first of [`DISTINCT_CONTRACTS`] contracts, each with its own bytecode.
    const FIRST_DISTINCT: u64 = 0x100;
    const DISTINCT_CONTRACTS: u64 = 8;
    const LOOP_SLOTS: u64 = 200;
    /// What slot 1 of [`HASHES_SLOT`] and [`CLEARS_SLOT`] holds in the store.
    const SLOT_ONE: u64 = 0x1234;
    /// For each item `i` from 1 to [`ITEMS`], reverts unless slot `2i` is non-zero and slot
    /// `2i + 1`, a time, is not after the block's: `require(amount > 0 && ts <= now)`.
    const REQUIRES_LOOP: Address = Address::repeat_byte(9);
    /// Stops at once when slot 0 is zero, else reads slots 1 to [`ITEMS`]:
    /// `if (count == 0) return;` before a loop.
    const EARLY_RETURN: Address = Address::repeat_byte(10);
    /// For each slot `i` from 1 to [`ITEMS`], reverts when it is already set: a claim that may
    /// be made only once, `require(claimed[i] == 0)`.
    const CLAIM_ONCE: Address = Address::repeat_byte(11);
    /// [`PACKED_LOOP`] reverting with `Panic(0x12)`, as newer compilers do, instead of `INVALID`.
    const PANIC_DIVISION: Address = Address::repeat_byte(12);
    /// [`PACKED_LOOP`] reverting with `Panic(0x11)`, an overflow, instead of `INVALID`.
    const PANIC_OVERFLOW: Address = Address::repeat_byte(13);
    /// Reads slot 1, then counts down from 400,000 in a loop that reads no state.
    const LONG_LOOP: Address = Address::repeat_byte(14);
    const ITEMS: u64 = 100;

    fn packed_loop_code() -> Bytes {
        packed_loop_code_ending(&[0xfe])
    }

    /// `revert(Panic(code))`
    fn panic_revert(code: u8) -> Vec<u8> {
        vec![
            0x63, 0x4e, 0x48, 0x7b, 0x71, 0x60, 0xe0, 0x1b, 0x60, 0x00, 0x52, 0x60, code, 0x60,
            0x04, 0x52, 0x60, 0x24, 0x60, 0x00, 0xfd,
        ]
    }

    /// [`PACKED_LOOP`]'s code with `halt` run when a divisor is zero.
    fn packed_loop_code_ending(halt: &[u8]) -> Bytes {
        let mask = [0xff; 9];
        let mut code = vec![0x60, 0x01, 0x5b, 0x80, 0x54, 0x80, 0x60, 0x48, 0x1c, 0x68];
        // share = (v >> 72) & mask; if share == 0 jump to INVALID
        code.extend_from_slice(&mask);
        code.extend_from_slice(&[0x16, 0x80, 0x15, 0x60, 0x32, 0x57, 0x90, 0x68]);
        // (v & mask) / share; i += 1; loop while i <= LOOP_SLOTS
        code.extend_from_slice(&mask);
        code.extend_from_slice(&[
            0x16, 0x04, 0x50, 0x60, 0x01, 0x01, 0x80, 0x60, 0xc9, 0x11, 0x60, 0x02, 0x57, 0x00,
            0x5b,
        ]);
        code.extend_from_slice(halt);
        assert_eq!(code[50], 0x5b, "halt jump destination");
        Bytes::from(code)
    }

    fn code_of(address: Address) -> Option<Code> {
        let bytecode = if address == PACKED_LOOP {
            packed_loop_code()
        } else if address == ALWAYS_INVALID {
            // sload(1); sload(2); invalid
            Bytes::from(vec![0x60, 0x01, 0x54, 0x50, 0x60, 0x02, 0x54, 0x50, 0xfe])
        } else if address == GUARDED {
            // if sload(0) == 0 { revert } stop
            Bytes::from(vec![
                0x60, 0x00, 0x54, 0x15, 0x60, 0x08, 0x57, 0x00, 0x5b, 0x60, 0x00, 0x80, 0xfd,
            ])
        } else if address == HASHES_SLOT {
            // v = sload(1); if v == 0 { invalid } mstore(0, v);
            // staticcall(gas, 0x02, 0, 512, 512, 32); stop
            Bytes::from(vec![
                0x60, 0x01, 0x54, 0x80, 0x15, 0x60, 0x1b, 0x57, 0x60, 0x00, 0x52, 0x60, 0x20, 0x61,
                0x02, 0x00, 0x61, 0x02, 0x00, 0x60, 0x00, 0x60, 0x02, 0x5a, 0xfa, 0x50, 0x00, 0x5b,
                0xfe,
            ])
        } else if address == REQUIRES_LOOP {
            // for i in 1..=ITEMS { if sload(2i) == 0 || now < sload(2i + 1) { revert } }
            Bytes::from(vec![
                0x60, 0x01, 0x5b, 0x80, 0x80, 0x01, 0x80, 0x54, 0x15, 0x60, 0x20, 0x57, 0x60, 0x01,
                0x01, 0x54, 0x42, 0x10, 0x60, 0x20, 0x57, 0x60, 0x01, 0x01, 0x80, 0x60, 0x65, 0x11,
                0x60, 0x02, 0x57, 0x00, 0x5b, 0x60, 0x00, 0x80, 0xfd,
            ])
        } else if address == EARLY_RETURN {
            // if sload(0) == 0 { stop } for i in 1..=ITEMS { sload(i) }
            Bytes::from(vec![
                0x60, 0x00, 0x54, 0x15, 0x60, 0x18, 0x57, 0x60, 0x01, 0x5b, 0x80, 0x54, 0x50, 0x60,
                0x01, 0x01, 0x80, 0x60, 0x65, 0x11, 0x60, 0x09, 0x57, 0x00, 0x5b, 0x00,
            ])
        } else if address == CLAIM_ONCE {
            // for i in 1..=ITEMS { if sload(i) != 0 { revert } }
            Bytes::from(vec![
                0x60, 0x01, 0x5b, 0x80, 0x54, 0x60, 0x13, 0x57, 0x60, 0x01, 0x01, 0x80, 0x60, 0x65,
                0x11, 0x60, 0x02, 0x57, 0x00, 0x5b, 0x60, 0x00, 0x80, 0xfd,
            ])
        } else if address == PANIC_DIVISION {
            packed_loop_code_ending(&panic_revert(0x12))
        } else if address == PANIC_OVERFLOW {
            packed_loop_code_ending(&panic_revert(0x11))
        } else if address == LONG_LOOP {
            // sload(1); for (i = 400_000; i != 0; i--) {} stop
            Bytes::from(vec![
                0x60, 0x01, 0x54, 0x50, 0x62, 0x06, 0x1a, 0x80, 0x5b, 0x60, 0x01, 0x90, 0x03, 0x80,
                0x60, 0x08, 0x57, 0x00,
            ])
        } else if address == CLEARS_SLOT {
            // if sload(1) == 0 { invalid } sstore(1, 0); stop
            Bytes::from(vec![
                0x60, 0x01, 0x54, 0x80, 0x15, 0x60, 0x0f, 0x57, 0x50, 0x60, 0x00, 0x60, 0x01, 0x55,
                0x00, 0x5b, 0xfe,
            ])
        } else if address.as_bytes()[..12] == [0; 12]
            && (FIRST_DISTINCT..FIRST_DISTINCT + DISTINCT_CONTRACTS)
                .contains(&address.to_low_u64_be())
        {
            // push1 <n>; stop: a different bytecode per contract
            Bytes::from(vec![0x60, address.as_bytes()[19], 0x00])
        } else {
            return None;
        };
        Some(Code::from_bytecode(bytecode, &NativeCrypto))
    }

    /// Slot `i` of the packed loop: share 1 above a payout of `i`.
    fn packed(i: u64) -> U256 {
        (U256::one() << 72) | U256::from(i)
    }

    fn chain_config() -> ChainConfig {
        ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            terminal_total_difficulty: Some(0),
            terminal_total_difficulty_passed: true,
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            ..Default::default()
        }
    }

    fn header() -> BlockHeader {
        BlockHeader {
            coinbase: COINBASE,
            number: 100,
            timestamp: 1_700_000_012,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            excess_blob_gas: Some(0),
            ..Default::default()
        }
    }

    /// The state beneath the block's cache: the contracts above, the packed loop's slots `1..=`
    /// [`LOOP_SLOTS`] holding [`packed`] values, and the guard set.
    struct Store;

    impl Database for Store {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(match code_of(address) {
                Some(code) => AccountState {
                    nonce: 1,
                    code_hash: code.hash,
                    ..Default::default()
                },
                None => AccountState {
                    balance: U256::from(10u64).pow(U256::from(20)),
                    ..Default::default()
                },
            })
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            let key = key.to_low_u64_be();
            Ok(
                if (address == PACKED_LOOP
                    || address == PANIC_DIVISION
                    || address == PANIC_OVERFLOW)
                    && (1..=LOOP_SLOTS).contains(&key)
                {
                    packed(key)
                } else if address == REQUIRES_LOOP && (2..=2 * ITEMS + 1).contains(&key) {
                    // amounts at even slots, past times at odd ones
                    U256::from(if key.is_multiple_of(2) { 5 } else { 1_000 })
                } else if address == EARLY_RETURN && key <= ITEMS {
                    U256::from(3)
                } else if address == GUARDED && key == 0 {
                    U256::one()
                } else if address == ALWAYS_INVALID {
                    U256::from(7)
                } else if (address == HASHES_SLOT || address == CLEARS_SLOT) && key == 1 {
                    U256::from(SLOT_ONE)
                } else {
                    U256::zero()
                },
            )
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(chain_config())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok([
                PACKED_LOOP,
                ALWAYS_INVALID,
                GUARDED,
                HASHES_SLOT,
                CLEARS_SLOT,
                REQUIRES_LOOP,
                EARLY_RETURN,
                CLAIM_ONCE,
                PANIC_DIVISION,
                PANIC_OVERFLOW,
                LONG_LOOP,
            ]
            .into_iter()
            .chain(distinct_contracts())
            .filter_map(code_of)
            .find(|code| code.hash == code_hash)
            .unwrap_or_default())
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata {
                length: self.get_account_code(code_hash)?.len() as u64,
            })
        }
    }

    fn distinct_contracts() -> impl Iterator<Item = Address> {
        (FIRST_DISTINCT..FIRST_DISTINCT + DISTINCT_CONTRACTS).map(Address::from_low_u64_be)
    }

    /// The block's cache as execution leaves it when it posts the transaction: the sender, the
    /// coinbase and the called contract with its code loaded, none of its storage.
    fn cache(contract: Address) -> Arc<dyn Database> {
        cache_with_precompile_cache(contract, false)
    }

    fn cache_with_precompile_cache(contract: Address, precompile_cache: bool) -> Arc<dyn Database> {
        cache_over(Arc::new(Store), contract, precompile_cache)
    }

    /// [`cache`] over `store`.
    fn cache_over(
        store: Arc<dyn Database>,
        contract: Address,
        precompile_cache: bool,
    ) -> Arc<dyn Database> {
        let cache = CachingDatabase::new(store, precompile_cache);
        for address in [SENDER, COINBASE, contract] {
            let state = cache.get_account_state(address).unwrap();
            cache.get_account_code(state.code_hash).unwrap();
        }
        Arc::new(cache)
    }

    /// [`Store`] running a hook before each storage read, which fails the read when the hook
    /// fails.
    struct SlotReadHook<F>(F);

    impl<F: Fn() -> Result<(), DatabaseError> + Send + Sync> Database for SlotReadHook<F> {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Store.get_account_state(address)
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            (self.0)()?;
            Store.get_storage_value(address, key)
        }
        fn get_block_hash(&self, number: u64) -> Result<H256, DatabaseError> {
            Store.get_block_hash(number)
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Store.get_chain_config()
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Store.get_account_code(code_hash)
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Store.get_code_metadata(code_hash)
        }
    }

    /// A block's read-ahead state with Core 0's gas budget at the 30M floor and Wave 1's at 15M.
    fn new_read_ahead() -> ReadAhead {
        let read_ahead = ReadAhead::new(Arc::new(CommittedOverlay::default()));
        read_ahead.set_gas(30_000_000);
        read_ahead
    }

    fn call(contract: Address, gas_limit: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 2_000_000_000,
            gas_limit,
            to: TxKind::Call(contract),
            ..Default::default()
        })
    }

    /// Runs one Core-0 discovery round for `tx` over `cache` the way a read-ahead thread does,
    /// returning the keys found and the gas each rerun was charged.
    fn round(
        read_ahead: &ReadAhead,
        cache: &Arc<dyn Database>,
        tx: &Transaction,
    ) -> (Option<WarmMisses>, Vec<u64>) {
        let (misses, reports) = round_reports(read_ahead, cache, tx);
        let charged = reports.iter().map(|(charged, _, _)| *charged).collect();
        (misses, charged)
    }

    /// The gas a rerun was charged, with its report's `gas_used`, `gas_spent` and
    /// `gas_refunded` when it finished, and what it answered for missing slots.
    type Charge = (u64, Option<(u64, u64, u64)>, U256);

    /// What each rerun of a round answered for missing slots.
    fn answers(charges: &[Charge]) -> Vec<U256> {
        charges.iter().map(|(_, _, answer)| *answer).collect()
    }

    fn every_byte_set() -> U256 {
        U256::from_big_endian(&NONZERO_SLOT_ANSWER)
    }

    /// [`round`], returning each rerun's [`Charge`].
    fn round_reports(
        read_ahead: &ReadAhead,
        cache: &Arc<dyn Database>,
        tx: &Transaction,
    ) -> (Option<WarmMisses>, Vec<Charge>) {
        round_reports_until(read_ahead, cache, tx, &|| false)
    }

    /// [`round_reports`] with `stopped` deciding whether execution passed the transaction.
    fn round_reports_until(
        read_ahead: &ReadAhead,
        cache: &Arc<dyn Database>,
        tx: &Transaction,
        stopped: &dyn Fn() -> bool,
    ) -> (Option<WarmMisses>, Vec<Charge>) {
        let config = EVMConfig::new_from_chain_config(&chain_config(), &header());
        let mut charged = Vec::new();
        let mut rerun = |view: Arc<DiscoveryDb>| {
            let answer = view.missing_slot;
            let mut db = GeneralizedDatabase::new(view);
            let report = LEVM::run_tx_in_block_with_cancel(
                tx,
                SENDER,
                &header(),
                &mut db,
                VMType::L1,
                U256::zero(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
                &mut None,
                true,
                true,
                &NativeCrypto,
                config,
                1,
                None,
                None,
            );
            let gas = match &report {
                Ok(Ok(r)) => Some((r.gas_used, r.gas_spent, r.gas_refunded)),
                _ => None,
            };
            charged.push((rerun_gas_used(&report, tx.gas_limit()), gas, answer));
            report
        };
        let misses = read_ahead.discovery_round(
            false,
            read_ahead.lane_gas(false),
            tx.gas_limit(),
            &|| cache.clone(),
            &mut rerun,
            stopped,
        );
        (misses, charged)
    }

    fn stat(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    /// A divisor packed above a slot's low byte reads as zero with the answer 1, so the first
    /// rerun SHALL stop on `INVALID` at the loop's first slot and the round SHALL rerun it with
    /// every byte set, finding every slot of the loop. With them fetched, the next round's
    /// rerun completes and finds nothing.
    #[test]
    fn a_packed_divisor_falls_through_from_one_to_every_byte_set() {
        let cache = cache(PACKED_LOOP);
        let tx = call(PACKED_LOOP, 1_000_000);
        let read_ahead = new_read_ahead();

        let (misses, charges) = round_reports(&read_ahead, &cache, &tx);
        let charged: Vec<u64> = charges.iter().map(|charge| charge.0).collect();
        let misses = misses.unwrap();
        assert_eq!(answers(&charges), vec![U256::one(), every_byte_set()]);
        assert_eq!(charged[0], 1_000_000, "the INVALID rerun burns its gas");
        assert_eq!(misses.slots.len(), LOOP_SLOTS as usize);
        assert_eq!(stat(&read_ahead.stats.retries), 1);

        let (misses, all_granted) = read_ahead.grant(false, misses);
        assert!(all_granted);
        fetch_misses(&cache, misses, FetchSampling::LocalOnly, false);
        let (misses, charged) = round(&read_ahead, &cache, &tx);
        assert!(misses.unwrap().is_empty());
        assert_eq!(charged.len(), 1);
        assert_eq!(stat(&read_ahead.stats.retries), 1);
    }

    /// A rerun that fails whatever the answer SHALL be rerun at most twice: with every byte set,
    /// then with 0.
    #[test]
    fn a_round_reruns_at_most_three_times() {
        let read_ahead = new_read_ahead();
        let (misses, charges) = round_reports(
            &read_ahead,
            &cache(ALWAYS_INVALID),
            &call(ALWAYS_INVALID, 1_000_000),
        );
        assert_eq!(
            answers(&charges),
            vec![U256::one(), every_byte_set(), U256::zero()]
        );
        assert!(charges.iter().all(|charge| charge.0 == 1_000_000));
        assert_eq!(misses.unwrap().slots.len(), 2);
        assert_eq!(stat(&read_ahead.stats.retries), 2);
    }

    /// A rerun that succeeds, or that fails without missing a slot, SHALL end the round: a
    /// guard that a value is set passes with the answer 1 at once.
    #[test]
    fn a_round_ends_when_a_rerun_succeeds_or_misses_no_slot() {
        let read_ahead = new_read_ahead();
        let (misses, charged) = round(&read_ahead, &cache(GUARDED), &call(GUARDED, 1_000_000));
        assert_eq!(charged.len(), 1);
        assert_eq!(misses.unwrap().slots.len(), 1);

        let cache = cache(ALWAYS_INVALID);
        cache
            .get_storage_value(ALWAYS_INVALID, H256::from_low_u64_be(1))
            .unwrap();
        cache
            .get_storage_value(ALWAYS_INVALID, H256::from_low_u64_be(2))
            .unwrap();
        let (misses, charged) = round(&read_ahead, &cache, &call(ALWAYS_INVALID, 1_000_000));
        assert_eq!(charged.len(), 1);
        assert!(misses.unwrap().is_empty());
        assert_eq!(stat(&read_ahead.stats.retries), 0);
    }

    /// The retry SHALL be charged to the lane's gas budget like any rerun, refunded what it did
    /// not use, and refused when the budget cannot cover the transaction's gas limit.
    #[test]
    fn a_retry_is_charged_to_the_lane_gas_budget() {
        let read_ahead = new_read_ahead();
        let (_, charged) = round(
            &read_ahead,
            &cache(PACKED_LOOP),
            &call(PACKED_LOOP, 1_000_000),
        );
        assert_eq!(charged.len(), 2);
        assert!(charged[1] < 1_000_000, "the retry finishes the loop");
        let total: u64 = charged.iter().sum();
        assert_eq!(
            read_ahead.gas_left.load(Ordering::Relaxed),
            30_000_000 - total
        );
        assert_eq!(stat(&read_ahead.stats.gas_used), total);

        // A 20M-gas transaction's first rerun leaves 10M of the 30M budget: too little to retry.
        let read_ahead = new_read_ahead();
        let tx = call(PACKED_LOOP, 20_000_000);
        let (misses, charged) = round(&read_ahead, &cache(PACKED_LOOP), &tx);
        assert_eq!(charged, vec![20_000_000]);
        assert_eq!(misses.unwrap().slots.len(), 1);
        assert_eq!(stat(&read_ahead.stats.retries), 0);
        assert_eq!(stat(&read_ahead.stats.refused_gas), 1);
        assert_eq!(read_ahead.gas_left.load(Ordering::Relaxed), 10_000_000);

        // With that left, the next round is refused before any rerun.
        let (misses, charged) = round(&read_ahead, &cache(PACKED_LOOP), &tx);
        assert!(misses.is_none());
        assert!(charged.is_empty());
        assert_eq!(stat(&read_ahead.stats.refused_gas), 2);
    }

    fn misses(slots: u64, accounts: u64) -> WarmMisses {
        let mut misses = WarmMisses::default();
        for i in 0..slots {
            misses
                .slots
                .insert((Address::repeat_byte(9), H256::from_low_u64_be(i)));
        }
        for i in 0..accounts {
            misses.accounts.insert(Address::from_low_u64_be(i + 1));
        }
        misses
    }

    /// The keys a lane fetches SHALL stay within its slot budget and its budget for keys of
    /// every kind, keeping accounts before slots and returning dropped slots to the slot budget.
    #[test]
    fn read_ahead_keys_stay_within_the_lane_slot_and_key_budgets() {
        let read_ahead = new_read_ahead();
        // 8,192 slots by the slot budget, then 12,288 keys with each account counted twice:
        // all 5,000 accounts and 2,288 slots.
        let (kept, all_granted) = read_ahead.grant(false, misses(9_000, 5_000));
        assert!(!all_granted);
        assert_eq!(kept.accounts.len(), 5_000);
        assert_eq!(kept.slots.len(), MAX_READ_AHEAD_KEYS - 2 * 5_000);
        assert_eq!(kept.charged_keys(), MAX_READ_AHEAD_KEYS);
        assert_eq!(read_ahead.keys_left(false), 0);
        assert_eq!(
            read_ahead.slots_left.load(Ordering::Relaxed),
            MAX_READ_AHEAD_SLOTS - (MAX_READ_AHEAD_KEYS - 2 * 5_000)
        );
        assert_eq!(stat(&read_ahead.stats.refused_slots), 1);
        assert_eq!(stat(&read_ahead.stats.refused_keys), 1);

        let (kept, all_granted) = read_ahead.grant(false, misses(10, 10));
        assert!(kept.is_empty());
        assert!(!all_granted);

        let (kept, all_granted) = read_ahead.grant(true, misses(5_000, 0));
        assert_eq!(kept.slots.len(), MAX_READ_AHEAD_SLOTS / 2);
        assert!(!all_granted);
        let (kept, all_granted) = read_ahead.grant(true, misses(0, 3_000));
        assert_eq!(
            kept.accounts.len(),
            (MAX_READ_AHEAD_KEYS / 2 - MAX_READ_AHEAD_SLOTS / 2) / 2
        );
        assert_eq!(read_ahead.keys_left(true), 0);
        assert!(!all_granted);
    }

    /// Fetching a contract account also fetches its bytecode, so accounts SHALL be charged two
    /// keys each: with a key budget of 10, eight cold contracts with distinct bytecodes are cut
    /// to five, and fetching them reads five accounts and five bytecodes.
    #[test]
    fn cold_contracts_and_their_bytecodes_stay_within_the_key_budget() {
        let read_ahead = new_read_ahead();
        read_ahead.keys_left.store(10, Ordering::Relaxed);
        let mut wanted = WarmMisses::default();
        wanted.accounts.extend(distinct_contracts());
        let (kept, all_granted) = read_ahead.grant(false, wanted);
        assert!(!all_granted);
        assert_eq!(kept.accounts.len(), 5);
        assert_eq!(read_ahead.keys_left(false), 0);

        let cache = cache(PACKED_LOOP);
        fetch_misses(&cache, kept, FetchSampling::LocalOnly, false);
        let accounts = distinct_contracts()
            .filter(|address| cache.cached_account_state(*address).is_some())
            .count();
        let bytecodes = distinct_contracts()
            .filter_map(code_of)
            .filter(|code| cache.cached_account_code(code.hash).is_some())
            .count();
        assert_eq!((accounts, bytecodes), (5, 5));
    }

    /// A lane whose key budget is spent SHALL start no rerun: the round is refused before any
    /// gas is taken.
    #[test]
    fn a_round_is_refused_once_the_lane_key_budget_is_spent() {
        let read_ahead = new_read_ahead();
        read_ahead.keys_left.store(0, Ordering::Relaxed);
        let (misses, charged) = round(
            &read_ahead,
            &cache(PACKED_LOOP),
            &call(PACKED_LOOP, 1_000_000),
        );
        assert!(misses.is_none());
        assert!(charged.is_empty());
        assert_eq!(stat(&read_ahead.stats.refused_keys), 1);
        assert_eq!(read_ahead.gas_left.load(Ordering::Relaxed), 30_000_000);
    }

    /// A rerun that clears a slot it read as non-zero earns a refund; it SHALL still be charged
    /// the gas it metered before refunds, so the refund returns nothing to the lane's budget.
    #[test]
    fn a_rerun_that_clears_a_slot_is_charged_its_gas_before_refunds() {
        let read_ahead = new_read_ahead();
        let (misses, charges) = round_reports(
            &read_ahead,
            &cache(CLEARS_SLOT),
            &call(CLEARS_SLOT, 1_000_000),
        );
        assert_eq!(misses.unwrap().slots.len(), 1);
        assert_eq!(answers(&charges), vec![U256::one()]);
        let (charge, report, _) = charges[0];
        let (gas_used, gas_spent, gas_refunded) = report.unwrap();
        assert!(gas_refunded > 0, "clearing the slot earns a refund");
        assert!(
            gas_used < gas_spent + gas_refunded,
            "gas_used is net of the refund"
        );
        assert_eq!(charge, gas_spent + gas_refunded);
        assert_eq!(
            read_ahead.gas_left.load(Ordering::Relaxed),
            30_000_000 - (gas_spent + gas_refunded)
        );
    }

    /// Once a rerun has answered a slot with a non-zero value, its precompile calls SHALL leave
    /// the block's precompile cache untouched, even with the cache enabled: their inputs may
    /// hold the answer. Execution over the same cache, reading the slot's stored value, does use
    /// it.
    #[test]
    fn a_nonzero_answer_never_reaches_the_block_precompile_cache() {
        let cache = cache_with_precompile_cache(HASHES_SLOT, true);
        let read_ahead = new_read_ahead();
        let tx = call(HASHES_SLOT, 1_000_000);
        let (misses, charged) = round(&read_ahead, &cache, &tx);
        assert_eq!(charged.len(), 1);

        let input = |first_word: U256| {
            let mut input = vec![0u8; 512];
            input[..32].copy_from_slice(&first_word.to_big_endian());
            input
        };
        let sha256 = ethrex_levm::precompiles::SHA2_256.address;
        let precompiles = cache.precompile_cache().unwrap();
        let answered = input(U256::one());
        assert!(precompiles.get(&sha256, &answered).is_none());

        let (misses, _) = read_ahead.grant(false, misses.unwrap());
        fetch_misses(&cache, misses, FetchSampling::LocalOnly, false);
        let config = EVMConfig::new_from_chain_config(&chain_config(), &header());
        let mut db = GeneralizedDatabase::new(cache.clone());
        let report = LEVM::run_tx_in_block_with_cancel(
            &tx,
            SENDER,
            &header(),
            &mut db,
            VMType::L1,
            U256::zero(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut None,
            true,
            true,
            &NativeCrypto,
            config,
            1,
            None,
            None,
        );
        assert!(matches!(&report, Ok(Ok(r)) if r.is_success()), "{report:?}");
        assert!(
            precompiles
                .get(&sha256, &input(U256::from(SLOT_ONE)))
                .is_some()
        );
        assert!(precompiles.get(&sha256, &answered).is_none());
    }

    /// The retry's non-zero answers SHALL never reach the block's cache: before the found keys
    /// are fetched the cache holds none of them, and after, each holds the store's value.
    #[test]
    fn nonzero_answers_never_reach_the_cache() {
        let cache = cache(PACKED_LOOP);
        let read_ahead = new_read_ahead();
        let (misses, charged) = round(&read_ahead, &cache, &call(PACKED_LOOP, 1_000_000));
        assert_eq!(charged.len(), 2);
        let key = |i: u64| H256::from_low_u64_be(i);
        for i in 1..=LOOP_SLOTS {
            assert_eq!(cache.cached_storage_value(PACKED_LOOP, key(i)), None);
        }
        let (misses, _) = read_ahead.grant(false, misses.unwrap());
        fetch_misses(&cache, misses, FetchSampling::LocalOnly, false);
        for i in 1..=LOOP_SLOTS {
            let cached = cache.cached_storage_value(PACKED_LOOP, key(i));
            assert_eq!(cached, Some(packed(i)));
            assert_ne!(cached, Some(every_byte_set()));
            assert_ne!(cached, Some(U256::one()));
        }
    }

    /// Runs `tx` once over a discovery view answering missing slots with 0, as discovery did
    /// before answering 1 first, returning whether it succeeded and the slots it missed.
    fn zero_answered_run(cache: &Arc<dyn Database>, tx: &Transaction) -> (bool, usize) {
        let view = Arc::new(DiscoveryDb::new(cache.clone()));
        let mut db = GeneralizedDatabase::new(view.clone());
        let config = EVMConfig::new_from_chain_config(&chain_config(), &header());
        let report = LEVM::run_tx_in_block_with_cancel(
            tx,
            SENDER,
            &header(),
            &mut db,
            VMType::L1,
            U256::zero(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut None,
            true,
            true,
            &NativeCrypto,
            config,
            1,
            None,
            None,
        );
        let success = matches!(&report, Ok(Ok(r)) if r.is_success());
        (success, view.take_misses().slots.len())
    }

    /// Checks that a stored amount is positive and a stored time is past SHALL pass with the
    /// answer 1, so one rerun finds every slot of the loop; answering 0 first stops at the first.
    #[test]
    fn positive_and_past_checks_pass_with_the_first_answer() {
        let cache = cache(REQUIRES_LOOP);
        let tx = call(REQUIRES_LOOP, 1_000_000);
        assert_eq!(zero_answered_run(&cache, &tx), (false, 1));
        let read_ahead = new_read_ahead();
        let (misses, charges) = round_reports(&read_ahead, &cache, &tx);
        assert_eq!(answers(&charges), vec![U256::one()]);
        assert_eq!(misses.unwrap().slots.len(), 2 * ITEMS as usize);
        assert_eq!(stat(&read_ahead.stats.retries), 0);
    }

    /// A transaction that returns early when a stored count is zero SHALL not end discovery
    /// there: with the answer 1 the rerun goes on to the loop behind the check.
    #[test]
    fn an_early_return_on_zero_does_not_stall_discovery() {
        let cache = cache(EARLY_RETURN);
        let tx = call(EARLY_RETURN, 1_000_000);
        assert_eq!(zero_answered_run(&cache, &tx), (true, 1));
        let (misses, charges) = round_reports(&new_read_ahead(), &cache, &tx);
        assert_eq!(answers(&charges), vec![U256::one()]);
        assert_eq!(misses.unwrap().slots.len(), ITEMS as usize + 1);
    }

    /// A check that a stored value is still unset fails with the answer 1; the round SHALL
    /// rerun it with 0 and find every slot of the loop.
    #[test]
    fn a_still_unset_check_falls_through_from_one_to_zero() {
        let cache = cache(CLAIM_ONCE);
        let (misses, charges) =
            round_reports(&new_read_ahead(), &cache, &call(CLAIM_ONCE, 1_000_000));
        assert_eq!(answers(&charges), vec![U256::one(), U256::zero()]);
        assert_eq!(misses.unwrap().slots.len(), ITEMS as usize);
    }

    /// A division-by-zero panic after the answer 1 SHALL be rerun with every byte set, as an
    /// `INVALID` halt is; any other panic SHALL be rerun with 0 instead.
    #[test]
    fn only_a_division_by_zero_panic_goes_to_every_byte_set() {
        let (misses, charges) = round_reports(
            &new_read_ahead(),
            &cache(PANIC_DIVISION),
            &call(PANIC_DIVISION, 1_000_000),
        );
        assert_eq!(answers(&charges), vec![U256::one(), every_byte_set()]);
        assert_eq!(misses.unwrap().slots.len(), LOOP_SLOTS as usize);

        let (misses, charges) = round_reports(
            &new_read_ahead(),
            &cache(PANIC_OVERFLOW),
            &call(PANIC_OVERFLOW, 1_000_000),
        );
        assert_eq!(answers(&charges), vec![U256::one(), U256::zero()]);
        assert_eq!(misses.unwrap().slots.len(), 1);
    }

    /// A round whose transaction execution has already passed SHALL start no rerun and charge
    /// nothing.
    #[test]
    fn a_rerun_cancelled_before_it_starts_is_not_run_or_charged() {
        let read_ahead = new_read_ahead();
        let (misses, charges) = round_reports_until(
            &read_ahead,
            &cache(REQUIRES_LOOP),
            &call(REQUIRES_LOOP, 1_000_000),
            &|| true,
        );
        assert!(misses.is_none());
        assert!(charges.is_empty());
        assert_eq!(read_ahead.gas_left.load(Ordering::Relaxed), 30_000_000);
        assert_eq!(stat(&read_ahead.stats.gas_used), 0);
    }

    /// A rerun that completes after execution passed its transaction SHALL be charged the gas it
    /// metered, and its keys SHALL be dropped.
    #[test]
    fn a_rerun_overtaken_after_it_completes_is_charged_and_its_keys_dropped() {
        let read_ahead = new_read_ahead();
        // Not passed before the rerun starts; passed by the time it returns.
        let checks = AtomicUsize::new(0);
        let (misses, charges) = round_reports_until(
            &read_ahead,
            &cache(REQUIRES_LOOP),
            &call(REQUIRES_LOOP, 1_000_000),
            &|| checks.fetch_add(1, Ordering::Relaxed) >= 1,
        );
        assert!(misses.is_none());
        assert_eq!(charges.len(), 1);
        let charged = charges[0].0;
        assert!(charged > 21_000 && charged < 1_000_000, "{charged}");
        assert_eq!(
            read_ahead.gas_left.load(Ordering::Relaxed),
            30_000_000 - charged
        );
        assert_eq!(stat(&read_ahead.stats.gas_used), charged);
    }

    /// A unit of one transaction above [`HEAVY_UPFRONT_DISCOVERY_GAS`] SHALL be discovered up
    /// front on a warm store and a cold one alike; lighter or grouped units keep their passes.
    #[test]
    fn heavy_transactions_are_discovered_up_front_on_any_store() {
        let heavy = HEAVY_UPFRONT_DISCOVERY_GAS;
        let up_front = (HEAVY_UPFRONT_DISCOVERY_ROUNDS, true);
        assert_eq!(
            unit_discovery_passes(true, false, true, heavy + 1, false),
            up_front
        );
        assert_eq!(
            unit_discovery_passes(true, true, true, 12_000_000, true),
            up_front
        );
        assert_eq!(
            unit_discovery_passes(true, false, true, heavy, false),
            (0, false)
        );
        assert_eq!(
            unit_discovery_passes(true, false, false, 20_000_000, false),
            (0, false)
        );
        assert_eq!(
            unit_discovery_passes(false, false, true, 20_000_000, false),
            (0, false)
        );
        assert_eq!(
            unit_discovery_passes(true, true, true, 1_000_000, false),
            (HEAVY_DISCOVERY_PASSES, false)
        );
        assert_eq!(
            unit_discovery_passes(true, false, true, 100_000, true),
            (1, false)
        );
    }

    /// A block's warming state with Core 0's read-ahead gas at the 30M floor.
    fn new_results() -> WarmedTxs {
        let results = WarmedTxs::new(1);
        results.read_ahead.set_gas(30_000_000);
        results
    }

    /// Runs [`LEVM::discover_heavy_tx_up_front`] for `tx` at position 0 over `cache`, returning
    /// how it ended and how many reruns it made.
    fn up_front(
        results: &WarmedTxs,
        cache: &Arc<dyn Database>,
        tx: &Transaction,
    ) -> (UpfrontOutcome, usize) {
        let (outcome, completed) = up_front_with(results, cache, tx, &|| {});
        (outcome, completed.len())
    }

    /// [`up_front`], calling `before_rerun` as each rerun starts, returning how the discovery
    /// ended and whether each rerun ran to its end.
    fn up_front_with(
        results: &WarmedTxs,
        cache: &Arc<dyn Database>,
        tx: &Transaction,
        before_rerun: &dyn Fn(),
    ) -> (UpfrontOutcome, Vec<bool>) {
        let unit = WarmUnit {
            sender: SENDER,
            txs: vec![tx],
            tx_hashes: Vec::new(),
            positions: vec![0],
            split: false,
            prior_head_sender: false,
        };
        let config = EVMConfig::new_from_chain_config(&chain_config(), &header());
        let discovery_gas = DiscoveryGas::new(30_000_000);
        let mut completed = Vec::new();
        let outcome = LEVM::discover_heavy_tx_up_front(
            results,
            &unit,
            HEAVY_UPFRONT_DISCOVERY_ROUNDS,
            cache,
            &discovery_gas,
            &|| false,
            &mut |view: Arc<DiscoveryDb>, stopped: &(dyn Fn() -> bool + Sync)| {
                before_rerun();
                let report = LEVM::run_tx_in_block_with_cancel(
                    tx,
                    SENDER,
                    &header(),
                    &mut GeneralizedDatabase::new(view),
                    VMType::L1,
                    U256::zero(),
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut None,
                    true,
                    true,
                    &NativeCrypto,
                    config,
                    1,
                    None,
                    Some(stopped),
                );
                completed.push(matches!(report, Ok(Ok(_))));
                report
            },
        );
        (outcome, completed)
    }

    /// An up-front discovery SHALL fetch a cold heavy transaction's slots in its first round and
    /// stop after a round that finds nothing; over a warm cache it SHALL stop after one rerun.
    #[test]
    fn an_up_front_discovery_fetches_cold_state_and_stops_at_once_when_warm() {
        let results = new_results();
        let read_ahead = &results.read_ahead;
        let cache = cache(REQUIRES_LOOP);
        let tx = call(REQUIRES_LOOP, 12_000_000);
        assert_eq!(up_front(&results, &cache, &tx), (UpfrontOutcome::Done, 2));
        assert_eq!(stat(&read_ahead.stats.upfront_rounds), 1);
        assert_eq!(stat(&read_ahead.stats.upfront_reruns), 2);
        assert_eq!(stat(&read_ahead.stats.upfront_slots), 2 * ITEMS);
        for i in 2..=2 * ITEMS + 1 {
            assert!(
                cache
                    .cached_storage_value(REQUIRES_LOOP, H256::from_low_u64_be(i))
                    .is_some()
            );
        }

        let results = new_results();
        assert_eq!(up_front(&results, &cache, &tx), (UpfrontOutcome::Done, 1));
        assert_eq!(stat(&results.read_ahead.stats.upfront_rounds), 0);
    }

    /// The up-front discoveries of a block SHALL share one rerun budget, retries included, and
    /// stop once it is spent.
    #[test]
    fn up_front_reruns_stay_within_the_block_budget() {
        let results = new_results();
        let read_ahead = &results.read_ahead;
        read_ahead.upfront_reruns_left.store(2, Ordering::Relaxed);
        let (outcome, reruns) = up_front(
            &results,
            &cache(ALWAYS_INVALID),
            &call(ALWAYS_INVALID, 12_000_000),
        );
        assert_eq!(outcome, UpfrontOutcome::Done);
        assert_eq!(reruns, 2);
        assert_eq!(stat(&read_ahead.stats.upfront_reruns), 2);
        assert_eq!(stat(&read_ahead.stats.upfront_retries), 1);
        // The round's third rerun, then the next round's first, are refused.
        assert_eq!(stat(&read_ahead.stats.upfront_refused), 2);
        assert_eq!(read_ahead.upfront_reruns_left.load(Ordering::Relaxed), 0);
        assert_eq!(
            stat(&read_ahead.stats.gas_used),
            0,
            "read-ahead gas untouched"
        );
    }

    /// Heavy units discovered up front SHALL be taken first by Wave 1's heavy lanes, ahead of
    /// multi-Mgas units wherever they sit, then of the heavy units at the top of the block, which
    /// stay ahead of later ones.
    #[test]
    fn up_front_units_head_the_heavy_lanes() {
        let mut units = [
            (2, 2_000_000, false),
            (90, 9_000_000, false),
            (77, 12_000_000, true),
            (5, 800_000, false),
            (40, 1_500_000, false),
        ];
        units.sort_by_key(|&(position, gas, upfront)| heavy_unit_priority(position, gas, upfront));
        let order: Vec<usize> = units.iter().map(|unit| unit.0).collect();
        assert_eq!(order, vec![77, 90, 2, 5, 40]);
    }

    /// An up-front discovery SHALL continue after its first round whatever it found, and end
    /// after a later round that finds fewer than four keys or that a budget cut short.
    #[test]
    fn an_up_front_discovery_ends_on_a_low_yield_follow_up_round() {
        assert!(upfront_round_continues(0, 1, true));
        assert!(!upfront_round_continues(
            1,
            READ_AHEAD_MIN_ROUND_MISSES - 1,
            true
        ));
        assert!(upfront_round_continues(
            1,
            READ_AHEAD_MIN_ROUND_MISSES,
            true
        ));
        assert!(!upfront_round_continues(0, 1_000, false));
    }

    /// An up-front discovery SHALL not start for a transaction execution already runs, SHALL
    /// return [`UpfrontOutcome::Overtaken`] then, and while one runs a read-ahead for the same
    /// transaction SHALL see it as running.
    #[test]
    fn up_front_and_read_ahead_never_discover_the_same_transaction_at_once() {
        let results = new_results();
        let read_ahead = &results.read_ahead;
        {
            let _running = read_ahead.begin_upfront(0).unwrap();
            assert!(read_ahead.upfront_running(0));
            assert!(!read_ahead.upfront_running(1));
        }
        assert!(!read_ahead.upfront_running(0));

        read_ahead.arm(0);
        assert!(read_ahead.begin_upfront(0).is_none());
        let (outcome, reruns) = up_front(
            &results,
            &cache(REQUIRES_LOOP),
            &call(REQUIRES_LOOP, 12_000_000),
        );
        assert_eq!((outcome, reruns), (UpfrontOutcome::Overtaken, 0));
    }

    /// An up-front fetch SHALL go in small batches and stop between them once execution passes
    /// the transaction.
    #[test]
    fn an_overtaken_up_front_fetch_stops_after_one_small_batch() {
        let cache = cache(REQUIRES_LOOP);
        let mut misses = WarmMisses::default();
        for i in 0..3 * UPFRONT_FETCH_CHUNK_KEYS as u64 {
            misses
                .slots
                .insert((REQUIRES_LOOP, H256::from_low_u64_be(i)));
        }
        let checks = AtomicUsize::new(0);
        let completed = fetch_misses_in_chunks(&cache, misses, &|| {
            checks.fetch_add(1, Ordering::Relaxed) >= 1
        });
        assert!(!completed);
        let cached = (0..3 * UPFRONT_FETCH_CHUNK_KEYS as u64)
            .filter(|i| {
                cache
                    .cached_storage_value(REQUIRES_LOOP, H256::from_low_u64_be(*i))
                    .is_some()
            })
            .count();
        assert_eq!(cached, UPFRONT_FETCH_CHUNK_KEYS);
    }

    /// A view SHALL stop sharing the block's precompile cache as soon as it answers anything the
    /// cache lacks: a slot read as zero, an account read as absent, or a bytecode read as empty.
    #[test]
    fn any_answer_the_cache_lacks_stops_precompile_cache_sharing() {
        let cache = cache_with_precompile_cache(HASHES_SLOT, true);
        let fresh = || DiscoveryDb::new(cache.clone());

        let view = fresh();
        assert!(view.precompile_cache().is_some());
        view.get_storage_value(HASHES_SLOT, H256::from_low_u64_be(1))
            .unwrap();
        assert!(view.precompile_cache().is_none(), "zero slot answer");

        let view = fresh();
        view.get_account_state(Address::repeat_byte(0x77)).unwrap();
        assert!(view.precompile_cache().is_none(), "absent account answer");

        let view = fresh();
        view.get_account_code(H256::repeat_byte(0x77)).unwrap();
        assert!(view.precompile_cache().is_none(), "empty bytecode answer");

        let view = fresh();
        view.get_account_state(SENDER).unwrap();
        assert!(
            view.precompile_cache().is_some(),
            "cached reads keep sharing"
        );
    }

    /// A rerun that answered nothing the cache lacks read only stored values, so it SHALL keep
    /// using the block's precompile cache.
    #[test]
    fn a_rerun_over_stored_values_shares_the_block_precompile_cache() {
        let cache = cache_with_precompile_cache(HASHES_SLOT, true);
        cache
            .get_storage_value(HASHES_SLOT, H256::from_low_u64_be(1))
            .unwrap();
        cache
            .get_account_state(ethrex_levm::precompiles::SHA2_256.address)
            .unwrap();
        let (misses, charged) = round(&new_read_ahead(), &cache, &call(HASHES_SLOT, 1_000_000));
        assert!(misses.unwrap().is_empty());
        assert_eq!(charged.len(), 1);
        let mut input = vec![0u8; 512];
        input[..32].copy_from_slice(&U256::from(SLOT_ONE).to_big_endian());
        let sha256 = ethrex_levm::precompiles::SHA2_256.address;
        assert!(
            cache
                .precompile_cache()
                .unwrap()
                .get(&sha256, &input)
                .is_some()
        );
    }

    /// [`Store`] reading bytecodes in parallel on `pool`, as the node's store reads them on the
    /// global pool, counting the reads of each kind.
    struct PoolStore {
        pool: Arc<rayon::ThreadPool>,
        accounts: AtomicUsize,
        slots: AtomicUsize,
        codes: AtomicUsize,
    }

    impl Database for PoolStore {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            self.accounts.fetch_add(1, Ordering::Relaxed);
            Store.get_account_state(address)
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            self.slots.fetch_add(1, Ordering::Relaxed);
            Store.get_storage_value(address, key)
        }
        fn get_block_hash(&self, number: u64) -> Result<H256, DatabaseError> {
            Store.get_block_hash(number)
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Store.get_chain_config()
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Store.get_account_code(code_hash)
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Store.get_code_metadata(code_hash)
        }
        fn prefetch_codes(&self, code_hashes: &[H256]) -> Result<u64, DatabaseError> {
            self.pool.install(|| {
                code_hashes.into_par_iter().for_each(|_| {
                    self.codes.fetch_add(1, Ordering::Relaxed);
                });
            });
            Ok(0)
        }
    }

    /// A fetch of slots with accounts and bytecodes, run on a pool of one worker that the
    /// store's parallel bytecode reads also need, SHALL read every key and return.
    #[test]
    fn a_mixed_fetch_on_a_one_worker_pool_reads_every_key() {
        let pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap(),
        );
        let store = Arc::new(PoolStore {
            pool: pool.clone(),
            accounts: AtomicUsize::new(0),
            slots: AtomicUsize::new(0),
            codes: AtomicUsize::new(0),
        });
        let (done, finished) = std::sync::mpsc::channel();
        let fetch_store: Arc<dyn Database> = store.clone();
        std::thread::spawn(move || {
            pool.install(|| {
                let mut misses = WarmMisses::default();
                misses.accounts.insert(PACKED_LOOP);
                misses.codes.insert(code_of(GUARDED).unwrap().hash);
                for key in 1..=2 {
                    misses
                        .slots
                        .insert((PACKED_LOOP, H256::from_low_u64_be(key)));
                }
                fetch_misses(&fetch_store, misses, FetchSampling::LocalOnly, false);
            });
            let _ = done.send(());
        });
        assert!(
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "the fetch never returned"
        );
        assert!(store.accounts.load(Ordering::Relaxed) >= 1);
        assert_eq!(store.slots.load(Ordering::Relaxed), 2);
        // The bytecode asked for and the fetched account's.
        assert_eq!(store.codes.load(Ordering::Relaxed), 2);
    }

    /// Once execution enters the transaction, the up-front rerun in progress SHALL stop at once,
    /// and the discovery SHALL end overtaken without fetching, so no warming run follows it.
    #[test]
    fn an_up_front_rerun_stops_as_soon_as_execution_enters_the_transaction() {
        let results = new_results();
        let read_ahead = &results.read_ahead;
        let cache = cache(REQUIRES_LOOP);
        let (outcome, completed) =
            up_front_with(&results, &cache, &call(REQUIRES_LOOP, 12_000_000), &|| {
                read_ahead.arm(0)
            });
        assert_eq!(outcome, UpfrontOutcome::Overtaken);
        assert_eq!(completed, vec![false], "the rerun was cancelled");
        assert!(!read_ahead.upfront_running(0));
        assert_eq!(stat(&read_ahead.stats.upfront_rounds), 0);
        assert!(
            cache
                .cached_storage_value(REQUIRES_LOOP, H256::from_low_u64_be(2))
                .is_none()
        );
    }

    /// When execution enters the transaction during the discovery's last fetch, the discovery
    /// SHALL end overtaken, so the warming run that follows a completed discovery never starts.
    #[test]
    fn an_up_front_discovery_overtaken_during_its_last_fetch_skips_the_warming_run() {
        let results = new_results();
        let read_ahead = results.read_ahead.clone();
        let cache = cache_over(
            Arc::new(SlotReadHook(move || {
                read_ahead.arm(0);
                Ok::<(), DatabaseError>(())
            })),
            REQUIRES_LOOP,
            false,
        );
        // A slot budget short of what the first round finds makes its fetch the last.
        results
            .read_ahead
            .wave1_slots_left
            .store(10, Ordering::Relaxed);
        let (outcome, completed) =
            up_front_with(&results, &cache, &call(REQUIRES_LOOP, 12_000_000), &|| {});
        assert_eq!(completed, vec![true]);
        assert_eq!(stat(&results.read_ahead.stats.upfront_slots), 10);
        assert_eq!(outcome, UpfrontOutcome::Overtaken);
    }

    /// A discovery that reaches its admission while execution runs the transaction, and gets
    /// the registry only after execution ran it, SHALL be refused.
    #[test]
    fn an_up_front_discovery_admitted_after_execution_ran_the_transaction_is_refused() {
        let read_ahead = new_read_ahead();
        std::thread::scope(|scope| {
            let registry = read_ahead.upfront_positions.lock().unwrap();
            let admitted = scope.spawn(|| read_ahead.begin_upfront(0).is_some());
            // Let the discovery reach its admission while the registry is held.
            std::thread::sleep(std::time::Duration::from_millis(50));
            read_ahead.arm(0);
            read_ahead.disarm(0);
            drop(registry);
            assert!(!admitted.join().unwrap());
        });
        assert!(!read_ahead.upfront_running(0));
    }

    /// While execution moves from one transaction to the next, admission SHALL see every
    /// transaction execution has entered as running or run, never as not reached yet.
    #[test]
    fn admission_never_misses_a_transaction_execution_has_entered() {
        const POSITIONS: usize = 200_000;
        let read_ahead = new_read_ahead();
        let entered = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for position in 0..POSITIONS {
                    read_ahead.arm(position);
                    entered.store(position + 1, Ordering::Release);
                    read_ahead.disarm(position);
                }
            });
            let mut missed = 0;
            loop {
                let entered = entered.load(Ordering::Acquire);
                if entered > 0 && !read_ahead.is_core0_active_or_past(entered - 1) {
                    missed += 1;
                }
                if entered == POSITIONS {
                    break;
                }
            }
            assert_eq!(missed, 0);
        });
    }

    /// Keys that stay missing after their fetch, because it failed or the cache did not keep
    /// them, SHALL not count as new: the discovery SHALL end on a round that finds only them.
    #[test]
    fn keys_still_missing_after_their_fetch_do_not_keep_an_up_front_discovery_going() {
        let results = new_results();
        let read_ahead = &results.read_ahead;
        let cache = cache_over(
            Arc::new(SlotReadHook(|| {
                Err(DatabaseError::Custom("unreadable".to_string()))
            })),
            REQUIRES_LOOP,
            false,
        );
        let (outcome, completed) =
            up_front_with(&results, &cache, &call(REQUIRES_LOOP, 12_000_000), &|| {});
        assert_eq!(outcome, UpfrontOutcome::Done);
        assert_eq!(
            completed.len(),
            2,
            "a first round, then one with nothing new"
        );
        assert_eq!(stat(&read_ahead.stats.upfront_rounds), 1);
        assert_eq!(stat(&read_ahead.stats.upfront_slots), 2 * ITEMS);
    }

    /// When execution reaches the transaction after its up-front discovery ended, the warming
    /// run that follows SHALL not start, and a run that started before SHALL read nothing more.
    #[test]
    fn the_warming_run_after_an_up_front_discovery_reads_nothing_once_execution_reaches_it() {
        let results = new_results();
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let store: Arc<dyn Database> = Arc::new(SlotReadHook(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            Ok::<(), DatabaseError>(())
        }));
        let (outcome, _) = up_front(&results, &cache(GUARDED), &call(GUARDED, 12_000_000));
        assert_eq!(outcome, UpfrontOutcome::Done);
        let started = WarmingStore::until_reached(store.clone(), &results, 0).unwrap();
        started.get_storage_value(GUARDED, H256::zero()).unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        results.read_ahead.arm(0);
        assert!(WarmingStore::until_reached(store, &results, 0).is_none());
        assert!(
            started
                .get_storage_value(GUARDED, H256::from_low_u64_be(1))
                .is_err()
        );
        assert!(started.get_account_state(GUARDED).is_err());
        assert_eq!(
            reads.load(Ordering::Relaxed),
            1,
            "no read once execution reached it"
        );
    }

    /// `call(to, gas_limit)` signed with the private key whose bytes are all `key`.
    fn signed_call(key: u8, to: Address, gas_limit: u64) -> Transaction {
        use ethrex_rlp::encode::PayloadRLPEncode;
        use k256::ecdsa::SigningKey;
        let Transaction::EIP1559Transaction(tx) = call(to, gas_limit) else {
            unreachable!("call builds an EIP-1559 transaction")
        };
        let mut payload = vec![0x02u8];
        tx.encode_payload(&mut payload);
        let signing_key = SigningKey::from_bytes(&[key; 32].into()).unwrap();
        let (signature, recovery) = signing_key
            .sign_prehash_recoverable(&ethrex_common::utils::keccak(&payload).0)
            .unwrap();
        let bytes = signature.to_bytes();
        Transaction::EIP1559Transaction(EIP1559Transaction {
            signature_r: U256::from_big_endian(&bytes[..32]),
            signature_s: U256::from_big_endian(&bytes[32..]),
            signature_y_parity: recovery.to_byte().into(),
            ..tx
        })
    }

    /// Runs `f` with the process-wide cold-store classifier in warm mode, one such test at a
    /// time, and puts the classifier back as it found it.
    fn on_a_warm_store<R>(f: impl FnOnce() -> R) -> R {
        static WARM_STORE_TESTS: Mutex<()> = Mutex::new(());
        struct Restore(bool, u64);
        impl Drop for Restore {
            fn drop(&mut self) {
                COLD_STORE.cold_mode.store(self.0, Ordering::Release);
                COLD_STORE.disk_share_ppm.store(self.1, Ordering::Relaxed);
            }
        }
        let _one_at_a_time = WARM_STORE_TESTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _restore = Restore(
            COLD_STORE.cold_mode.load(Ordering::Acquire),
            COLD_STORE.disk_share_ppm.load(Ordering::Relaxed),
        );
        COLD_STORE.cold_mode.store(false, Ordering::Release);
        COLD_STORE.disk_share_ppm.store(0, Ordering::Relaxed);
        f()
    }

    /// What became of a heavy transaction's warming run that execution entered while it ran.
    struct EnteredWhileWarming {
        /// Whether the warming run was seen in flight before execution entered the transaction.
        handed_off: bool,
        /// Up-front discovery rounds that had run by then.
        rounds_before: u64,
        /// Whether the warming run was still in flight 10 s after execution entered.
        still_running: bool,
        /// Whether the warming run left a result for execution to take.
        left_a_result: bool,
    }

    /// Warms a block of `transactions` transfers on a pool of two workers and a warm store, with
    /// a 12M-gas call to [`LONG_LOOP`] at position `heavy` and `overlay_commits` transactions
    /// already committed. Once the heavy transaction's warming run is in its loop, execution
    /// enters that transaction.
    fn enter_the_heavy_transaction_while_it_warms(
        transactions: u8,
        heavy: usize,
        overlay_commits: u64,
    ) -> EnteredWhileWarming {
        let mut block_transactions: Vec<Transaction> = (1..=transactions)
            .map(|key| signed_call(key, Address::repeat_byte(0x77), 21_000))
            .collect();
        block_transactions[heavy] = signed_call(0xa0, LONG_LOOP, 12_000_000);
        let block = Block::new(
            header(),
            ethrex_common::types::BlockBody {
                transactions: block_transactions,
                ommers: Vec::new(),
                withdrawals: None,
            },
        );
        let results = WarmedTxs::new(block.body.transactions.len());
        results.read_ahead.set_gas(30_000_000);
        for key in 0..overlay_commits {
            results.overlay.publish(
                &[],
                &[(
                    (Address::repeat_byte(0x55), H256::from_low_u64_be(key)),
                    U256::one(),
                )],
                &[],
            );
        }
        let cache = cache(LONG_LOOP);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let cancelled = AtomicBool::new(false);
        let wait_while = |condition: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while condition() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        };
        on_a_warm_store(|| {
            std::thread::scope(|scope| {
                let warming = scope.spawn(|| {
                    pool.install(|| {
                        LEVM::warm_block(
                            &block,
                            cache.clone(),
                            VMType::L1,
                            &NativeCrypto,
                            &cancelled,
                            None,
                            Some(&results),
                            true,
                            None,
                            None,
                        )
                    })
                });
                wait_while(&|| !results.is_in_flight(heavy));
                let handed_off = results.is_in_flight(heavy);
                let rounds_before = stat(&results.read_ahead.stats.upfront_rounds);
                // Let the run get past its reads into its loop, which takes milliseconds: a read
                // after execution entered the transaction would stop the run by itself.
                std::thread::sleep(std::time::Duration::from_millis(1));
                results.read_ahead.arm(heavy);
                wait_while(&|| results.is_in_flight(heavy));
                let still_running = results.is_in_flight(heavy);
                // Execution is not running: end the block so the warmer returns.
                results.finish();
                warming.join().unwrap().unwrap();
                EnteredWhileWarming {
                    handed_off,
                    rounds_before,
                    still_running,
                    left_a_result: results.take(heavy).is_some(),
                }
            })
        })
    }

    /// On a warm store, a heavy transaction among the first of a block, which warming runs as
    /// soon as the block arrives, SHALL be discovered up front and then warmed; once execution
    /// enters it, that warming run SHALL stop at once, though it reads no state, and leave no
    /// result.
    #[test]
    fn a_heavy_transaction_at_the_top_of_a_block_is_discovered_up_front_on_a_warm_store() {
        let entered = enter_the_heavy_transaction_while_it_warms(40, 5, 0);
        assert!(entered.handed_off, "warming run after the discovery");
        assert!(entered.rounds_before >= 1, "discovered up front first");
        assert!(!entered.still_running);
        assert!(!entered.left_a_result, "stopped once execution entered");
    }

    /// The warming run that follows an up-front discovery further down a block, over the
    /// overlay of committed transactions, SHALL stop at once when execution enters the
    /// transaction, though it reads no state, and leave no result.
    #[test]
    fn a_warming_run_after_an_up_front_discovery_stops_once_execution_enters_the_transaction() {
        let entered = enter_the_heavy_transaction_while_it_warms(3, 1, 2);
        assert!(entered.handed_off, "warming run after the discovery");
        assert!(entered.rounds_before >= 1, "discovered up front first");
        assert!(!entered.still_running);
        assert!(!entered.left_a_result, "stopped once execution entered");
    }

    /// Once execution reaches the transaction, a warming run that reads through the overlay of
    /// committed transactions SHALL read nothing more, whether the overlay holds the key or not.
    #[test]
    fn a_warming_run_over_the_overlay_reads_nothing_once_execution_reaches_the_transaction() {
        let results = new_results();
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let store: Arc<dyn Database> = Arc::new(SlotReadHook(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            Ok::<(), DatabaseError>(())
        }));
        results
            .overlay
            .publish(&[], &[((GUARDED, H256::zero()), U256::from(9))], &[]);
        let cid = results.overlay.commit_id.load(Ordering::Acquire);
        let started = WarmingStore::until_reached(
            Arc::new(OverlayDb::new(store, results.overlay.clone(), cid)),
            &results,
            0,
        )
        .unwrap();
        assert_eq!(
            started.get_storage_value(GUARDED, H256::zero()).unwrap(),
            U256::from(9)
        );

        results.read_ahead.arm(0);
        assert!(started.get_storage_value(GUARDED, H256::zero()).is_err());
        assert!(
            started
                .get_storage_value(GUARDED, H256::from_low_u64_be(1))
                .is_err()
        );
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn select_tail_monster_prelaunch_filters_sorts_and_caps() {
        let make_tx = |gas_limit: u64, key_byte: u8| -> (Transaction, Address) {
            let tx = signed_call(key_byte, Address::zero(), gas_limit);
            let sender = tx.sender(&NativeCrypto).unwrap();
            (tx, sender)
        };

        // Outranking exclusions: invalid signature (11M) and head sender (10M) both rank above
        // sender_a (6M), proving both filters run before selection succeeds. Tie-break on equal
        // gas picks the earlier position (pos 34 vs pos 35).
        let invalid_sig = call(Address::zero(), 11_000_000);
        let (head_tx, head_sender) = make_tx(10_000_000, 1);
        let (below_thresh, _) = make_tx(TAIL_MONSTER_PRELAUNCH_MIN_GAS - 1, 2);
        let (m_6m_early, sender_a) = make_tx(6_000_000, 3);
        let (m_6m_late, _sender_b) = make_tx(6_000_000, 4);
        let (m_5m_c, _sender_c) = make_tx(5_000_000, 5);

        let tail_txs = [
            below_thresh,
            m_5m_c,
            m_6m_early,
            m_6m_late,
            head_tx,
            invalid_sig,
        ];
        let mut head_senders = FxHashSet::default();
        head_senders.insert(head_sender);

        let selected = select_tail_monster_prelaunch(
            &tail_txs,
            0,
            &head_senders,
            None,
            &NativeCrypto,
            &|| false,
        )
        .expect("expected monster selection");
        assert_eq!(selected.sender, sender_a);
        assert_eq!(selected.positions, vec![2]);

        // Below-threshold-only slice returns None.
        let small_only = [signed_call(
            6,
            Address::zero(),
            TAIL_MONSTER_PRELAUNCH_MIN_GAS - 1,
        )];
        assert!(
            select_tail_monster_prelaunch(
                &small_only,
                0,
                &head_senders,
                None,
                &NativeCrypto,
                &|| false,
            )
            .is_none()
        );

        // Adversarial scan cap: MAX_TAIL_MONSTER_SCAN_RECOVERIES higher-gas head-sender
        // transactions stop the scan before reaching a lower-gas non-head candidate.
        let mut adversarial: Vec<Transaction> = (0..MAX_TAIL_MONSTER_SCAN_RECOVERIES)
            .map(|_| signed_call(1, Address::zero(), 12_000_000))
            .collect();
        adversarial.push(signed_call(7, Address::zero(), 5_000_000));
        assert!(
            select_tail_monster_prelaunch(
                &adversarial,
                0,
                &head_senders,
                None,
                &NativeCrypto,
                &|| false,
            )
            .is_none()
        );

        // Cancellation halts selection immediately (both before and mid-scan).
        assert!(
            select_tail_monster_prelaunch(
                &tail_txs,
                0,
                &head_senders,
                None,
                &NativeCrypto,
                &|| true,
            )
            .is_none()
        );
        let calls = std::cell::Cell::new(0usize);
        assert!(
            select_tail_monster_prelaunch(
                &tail_txs,
                0,
                &head_senders,
                None,
                &NativeCrypto,
                &|| {
                    let n = calls.get();
                    calls.set(n + 1);
                    n >= 2
                },
            )
            .is_none()
        );
    }

    #[test]
    fn in_flight_finish_if_not_aborted_preserves_overlay_rewarm_marker() {
        let make_dummy_tx = || WarmedTx {
            sender_nonce: Some(0),
            account_reads: Vec::new(),
            slot_reads: Vec::new(),
            accounts: Vec::new(),
            slots: Vec::new(),
            codes: Vec::new(),
            coinbase_credit: U256::zero(),
            coinbase_touch: None,
            env_reads: BlockEnvReads::default(),
            cold_checked_addresses: Vec::new(),
            block_hash_reads: Vec::new(),
            prewarm_env: None,
            base_is_parent_store: true,
            base_parent_store: None,
            logs_bloom: None,
            provenance: CaptureProvenance::new(
                H256::zero(),
                Address::zero(),
                H256::zero(),
                0,
                &EVMConfig::new_from_chain_config(&ChainConfig::default(), &BlockHeader::default()),
                None,
            ),
            report: ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
        };

        // Ordering 1: revocation + overlay-rewarm marking before finish_if_not_aborted.
        let warmed = WarmedTxs::new(4);
        let abort = AtomicBool::new(false);
        let guard = warmed
            .try_begin_in_flight(1)
            .expect("slot 1 should be claimable");
        abort.store(true, Ordering::Release);
        warmed.mark_needs_overlay_warm(1);
        guard.finish_if_not_aborted(Some(make_dummy_tx()), Some(&abort));
        {
            let slot = warmed.slots[1].slot.lock().unwrap();
            assert!(!slot.in_flight);
            assert!(slot.tx.is_none(), "aborted pre-launch must not publish tx");
            assert!(
                slot.needs_overlay_warm,
                "aborted pre-launch must preserve Wave-2 overlay rewarm marker"
            );
            assert!(warmed.slots[1].ready_for_wave2.load(Ordering::Acquire));
        }

        // Ordering 2: finish_if_not_aborted before revocation + overlay-rewarm marking.
        let abort2 = AtomicBool::new(false);
        let guard2 = warmed
            .try_begin_in_flight(2)
            .expect("slot 2 should be claimable");
        guard2.finish_if_not_aborted(Some(make_dummy_tx()), Some(&abort2));
        abort2.store(true, Ordering::Release);
        warmed.mark_needs_overlay_warm(2);
        {
            let slot = warmed.slots[2].slot.lock().unwrap();
            assert!(!slot.in_flight);
            assert!(slot.tx.is_some());
            assert!(
                slot.needs_overlay_warm,
                "post-finish revocation must mark slot for Wave-2 overlay rewarm"
            );
            assert!(warmed.slots[2].ready_for_wave2.load(Ordering::Acquire));
        }
    }

    #[derive(Debug)]
    struct CountingRecoverCrypto {
        recover_calls: AtomicUsize,
    }

    impl CountingRecoverCrypto {
        fn new() -> Self {
            Self {
                recover_calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.recover_calls.load(Ordering::Relaxed)
        }
    }

    impl Crypto for CountingRecoverCrypto {
        fn uses_global_recovery_cache(&self) -> bool {
            cfg!(not(target_os = "zkvm"))
        }

        fn recover_signer(
            &self,
            sig: &[u8; 65],
            msg: &[u8; 32],
        ) -> Result<Address, ethrex_crypto::CryptoError> {
            self.recover_calls.fetch_add(1, Ordering::Relaxed);
            NativeCrypto.recover_signer(sig, msg)
        }
    }

    fn sign_eip7702_auth(
        key_byte: u8,
        chain_id: u64,
        target: Address,
        nonce: u64,
    ) -> AuthorizationTuple {
        use ethrex_rlp::encode::RLPEncode;
        use k256::ecdsa::SigningKey;
        let mut rlp_buf = Vec::with_capacity(128);
        rlp_buf.push(0x05u8);
        (U256::from(chain_id), target, nonce).encode(&mut rlp_buf);
        let msg = NativeCrypto.keccak256(&rlp_buf);
        let signing_key = SigningKey::from_bytes(&[key_byte; 32].into()).unwrap();
        let (sig, rid) = signing_key.sign_prehash_recoverable(&msg).unwrap();
        let bytes = sig.to_bytes();
        AuthorizationTuple {
            chain_id: U256::from(chain_id),
            address: target,
            nonce,
            y_parity: U256::from(rid.to_byte()),
            r_signature: U256::from_big_endian(&bytes[..32]),
            s_signature: U256::from_big_endian(&bytes[32..]),
        }
    }

    #[cfg(not(target_os = "zkvm"))]
    #[test]
    fn sender_reuse_via_global_signer_cache_and_zero_false_reuse_on_hash_mismatch() {
        let crypto = CountingRecoverCrypto::new();
        // Distinct signed txs with unique gas limits so their hashes never collide with other tests.
        let tx_a = signed_call(0x31, Address::from_low_u64_be(0x9001), 71_111);
        let tx_b = signed_call(0x32, Address::from_low_u64_be(0x9002), 71_222);
        let sender_a = tx_a.sender(&crypto).unwrap();
        assert_eq!(crypto.calls(), 1);
        tx_a.refresh_global_signer_cache(&crypto);
        assert_eq!(crypto.calls(), 1);

        // Freshly reconstructed copy of `tx_a` with empty `sender_cache` reuses `GLOBAL_SIGNER_CACHE`
        // on exact hash match with zero `recover_signer` calls.
        let tx_a_fresh = signed_call(0x31, Address::from_low_u64_be(0x9001), 71_111);
        assert_eq!(tx_a_fresh.cached_sender(), None);
        tx_a_fresh.seed_sender_from_global_cache_verified(&crypto);
        assert_eq!(tx_a_fresh.cached_sender(), Some(sender_a));

        // Unverified local `sender_cache` cannot be promoted into `GLOBAL_SIGNER_CACHE` by
        // `refresh_global_signer_cache`: probing a fresh copy of `tx_b` still misses and falls
        // back to canonical recovery.
        let tx_b_spoof = signed_call(0x32, Address::from_low_u64_be(0x9002), 71_222);
        if let Transaction::EIP1559Transaction(ref inner) = tx_b_spoof {
            let _ = inner.sender_cache.set(Address::repeat_byte(0xee));
        }
        tx_b_spoof.refresh_global_signer_cache(&crypto);
        assert_eq!(tx_b.cached_sender(), None);
        tx_b.seed_sender_from_global_cache_verified(&crypto);
        assert_eq!(tx_b.cached_sender(), None);

        let slice = [tx_a_fresh, tx_b];
        let recovered = recover_tx_slice_senders(&slice, &crypto, true, &|| false)
            .unwrap()
            .expect("not cancelled");
        assert_eq!(recovered[0].1, sender_a);
        assert_ne!(recovered[1].1, sender_a);
        // Only `tx_b` triggered a real `recover_signer` call (1 earlier for `tx_a`, +1 for `tx_b`).
        assert_eq!(crypto.calls(), 2);

        // Pre-cancelled slice stops immediately without invoking `recover_signer`.
        let tx_c = signed_call(0x33, Address::from_low_u64_be(0x9003), 71_333);
        assert!(
            recover_tx_slice_senders(std::slice::from_ref(&tx_c), &crypto, true, &|| true)
                .unwrap()
                .is_none()
        );
        assert_eq!(crypto.calls(), 2);
    }

    #[test]
    fn opt_out_crypto_provider_isolated_from_global_signer_cache_and_cancel_error_order() {
        // Custom provider that opts out of host caching (`uses_global_recovery_cache() == false`)
        // returns both a distinct synthetic address and a synthetic `keccak256` digest; it must
        // NEVER write into `inner_hash` or `GLOBAL_SIGNER_CACHE` or read a `NativeCrypto`-cached
        // sender.
        #[derive(Debug)]
        struct CustomSenderCrypto(Address);
        impl Crypto for CustomSenderCrypto {
            fn keccak256(&self, _input: &[u8]) -> [u8; 32] {
                [0x42; 32]
            }

            fn recover_signer(
                &self,
                _: &[u8; 65],
                _: &[u8; 32],
            ) -> Result<Address, ethrex_crypto::CryptoError> {
                Ok(self.0)
            }
        }
        let custom_addr = Address::repeat_byte(0xcc);
        let custom_crypto = CustomSenderCrypto(custom_addr);
        let tx_iso = signed_call(0x34, Address::from_low_u64_be(0x9004), 71_444);
        assert_eq!(tx_iso.hash(&custom_crypto), H256::repeat_byte(0x42));
        assert_eq!(tx_iso.sender(&custom_crypto).unwrap(), custom_addr);
        // `NativeCrypto` MUST compute the true canonical hash (not the synthetic `0x42..` digest)
        // and recover the true canonical sender even on the SAME `Transaction` instance.
        #[cfg(not(target_os = "zkvm"))]
        assert_ne!(tx_iso.hash(&NativeCrypto), H256::repeat_byte(0x42));

        // A fresh copy probed via `NativeCrypto` MUST miss `GLOBAL_SIGNER_CACHE` and recover the
        // true canonical sender, never `custom_addr`.
        let tx_iso_fresh = signed_call(0x34, Address::from_low_u64_be(0x9004), 71_444);
        tx_iso_fresh.seed_sender_from_global_cache_verified(&NativeCrypto);
        assert_eq!(tx_iso_fresh.cached_sender(), None);
        let canonical = tx_iso_fresh.sender(&NativeCrypto).unwrap();
        assert_ne!(canonical, custom_addr);
        #[cfg(not(target_os = "zkvm"))]
        {
            // Even when `tx_iso_fresh.sender_cache` holds `canonical`, the opt-out custom provider
            // bypasses it and invokes its own recovery in both `sender()` and `recover_tx_slice_senders`.
            assert_eq!(tx_iso_fresh.sender(&custom_crypto).unwrap(), custom_addr);
            let recovered = recover_tx_slice_senders(
                std::slice::from_ref(&tx_iso_fresh),
                &custom_crypto,
                true,
                &|| false,
            )
            .unwrap()
            .expect("not cancelled");
            assert_eq!(recovered[0].1, custom_addr);
        }

        // Deterministic lowest-index error reporting when multiple parallel misses fail, plus
        // early skipping of indices above the lowest failing index.
        #[derive(Debug)]
        struct IndexedFailCrypto;
        impl Crypto for IndexedFailCrypto {
            fn recover_signer(
                &self,
                sig: &[u8; 65],
                msg: &[u8; 32],
            ) -> Result<Address, ethrex_crypto::CryptoError> {
                if sig[0] == 0xAA {
                    Err(ethrex_crypto::CryptoError::InvalidSignature)
                } else if sig[0] == 0xBB {
                    Err(ethrex_crypto::CryptoError::RecoveryFailed)
                } else {
                    NativeCrypto.recover_signer(sig, msg)
                }
            }
        }
        let mut bad_lo = signed_call(0x35, Address::from_low_u64_be(0x9005), 71_555);
        if let Transaction::EIP1559Transaction(ref mut inner) = bad_lo {
            inner.signature_r = U256::from_big_endian(&[0xAA; 32]);
        }
        let mut bad_hi = signed_call(0x36, Address::from_low_u64_be(0x9006), 71_666);
        if let Transaction::EIP1559Transaction(ref mut inner) = bad_hi {
            inner.signature_r = U256::from_big_endian(&[0xBB; 32]);
        }
        let good_0 = signed_call(0x37, Address::from_low_u64_be(0x9007), 71_777);
        let good_1 = signed_call(0x38, Address::from_low_u64_be(0x9008), 71_888);
        let err = recover_tx_slice_senders(
            &[good_0, bad_lo, good_1, bad_hi],
            &IndexedFailCrypto,
            true,
            &|| false,
        )
        .unwrap_err();
        let err_msg = format!("{err}");
        assert!(
            err_msg.contains("Invalid") || err_msg.contains("invalid"),
            "expected lowest failing index (InvalidSignature), got: {err_msg}"
        );
    }

    #[cfg(not(target_os = "zkvm"))]
    #[test]
    fn eip7702_authorization_cache_parallel_warming_and_complete_tuple_keying() {
        let crypto = CountingRecoverCrypto::new();
        let target = Address::from_low_u64_be(0x7702);
        let auths: Vec<AuthorizationTuple> = (0u64..6)
            .map(|i| sign_eip7702_auth(0x41 + i as u8, 1, target, 10_000 + i))
            .collect();
        let type4_tx = Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id: 1,
            nonce: 0,
            gas_limit: 500_000,
            to: target,
            authorization_list: auths.clone(),
            ..Default::default()
        });

        // Pre-Prague fork and cancelled calls do zero recovery work.
        let auth_budget = AtomicUsize::new(MAX_EIP7702_PREWARM_AUTHS);
        warm_eip7702_authorizations(
            std::slice::from_ref(&type4_tx),
            1,
            Fork::Cancun,
            &crypto,
            &auth_budget,
            1,
            &|| false,
        );
        assert_eq!(crypto.calls(), 0);
        warm_eip7702_authorizations(
            std::slice::from_ref(&type4_tx),
            1,
            Fork::Prague,
            &crypto,
            &auth_budget,
            1,
            &|| true,
        );
        assert_eq!(crypto.calls(), 0);

        // Wrong-chain and u64::MAX-nonce tuples are skipped before ECDSA.
        let skipped_tx = Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id: 1,
            nonce: 0,
            gas_limit: 500_000,
            to: target,
            authorization_list: vec![
                sign_eip7702_auth(0x51, 999, target, 1),
                sign_eip7702_auth(0x52, 1, target, u64::MAX),
            ],
            ..Default::default()
        });
        warm_eip7702_authorizations(
            std::slice::from_ref(&skipped_tx),
            1,
            Fork::Prague,
            &crypto,
            &auth_budget,
            1,
            &|| false,
        );
        assert_eq!(crypto.calls(), 0);

        // Warming recovers each distinct eligible uncached tuple once.
        warm_eip7702_authorizations(
            std::slice::from_ref(&type4_tx),
            1,
            Fork::Prague,
            &crypto,
            &auth_budget,
            1,
            &|| false,
        );
        assert_eq!(crypto.calls(), auths.len());

        // Subsequent recovery hits the process-level cache with zero `recover_signer` calls.
        let mut authorities = Vec::new();
        for auth in &auths {
            assert!(ethrex_levm::utils::eip7702_cached_authority(auth).is_some());
            let addr = ethrex_levm::utils::eip7702_recover_address(auth, &crypto)
                .unwrap()
                .expect("valid signed auth");
            authorities.push(addr);
        }
        assert_eq!(crypto.calls(), auths.len());

        // A non-caching custom provider returning an operational error (`Unsupported`) never
        // poisons the host cache for `NativeCrypto`.
        #[derive(Debug)]
        struct UnsupportedRecoverCrypto;
        impl Crypto for UnsupportedRecoverCrypto {
            fn recover_signer(
                &self,
                _: &[u8; 65],
                _: &[u8; 32],
            ) -> Result<Address, ethrex_crypto::CryptoError> {
                Err(ethrex_crypto::CryptoError::Unsupported("mock"))
            }
        }
        let fresh_auth = sign_eip7702_auth(0x61, 1, target, 20_000);
        assert_eq!(
            ethrex_levm::utils::eip7702_recover_address(&fresh_auth, &UnsupportedRecoverCrypto)
                .unwrap(),
            None
        );
        assert_eq!(
            ethrex_levm::utils::eip7702_cached_authority(&fresh_auth),
            None
        );
        assert!(
            ethrex_levm::utils::eip7702_recover_address(&fresh_auth, &NativeCrypto)
                .unwrap()
                .is_some()
        );

        // Mutating ANY single field of the complete signed tuple MUST miss the cache.
        let base = auths[0];
        let mut diff_chain = base;
        diff_chain.chain_id = U256::from(2);
        let mut diff_addr = base;
        diff_addr.address = Address::from_low_u64_be(0x7703);
        let mut diff_nonce = base;
        diff_nonce.nonce = base.nonce + 1;
        let mut diff_parity = base;
        diff_parity.y_parity = if base.y_parity.is_zero() {
            U256::one()
        } else {
            U256::zero()
        };
        let mut diff_r = base;
        diff_r.r_signature = base.r_signature - U256::one();
        let mut diff_s = base;
        diff_s.s_signature = base.s_signature - U256::one();

        for mutated in [
            diff_chain,
            diff_addr,
            diff_nonce,
            diff_parity,
            diff_r,
            diff_s,
        ] {
            assert_eq!(
                ethrex_levm::utils::eip7702_cached_authority(&mutated),
                None,
                "mutated authorization tuple must not hit cache"
            );
            let _ = ethrex_levm::utils::eip7702_recover_address(&mutated, &crypto).unwrap();
        }
        assert_eq!(crypto.calls(), auths.len() + 6);
    }

    #[test]
    fn warm_store_dynamic_dirty_writes_trigger_sink_and_include_deletions() {
        // 1. `speculative_writes` includes storage writes, account info writes, and deletions.
        let mut db = GeneralizedDatabase::new(Arc::new(Store));
        let contract = Address::from_low_u64_be(0xabc1);
        let deleted = Address::from_low_u64_be(0xabc2);
        let slot = H256::from_low_u64_be(7);
        db.get_account_mut(contract)
            .unwrap()
            .storage
            .insert(slot, U256::from(42));
        db.get_account_mut(contract).unwrap().status = AccountStatus::Modified;
        db.get_account_mut(deleted).unwrap().status = AccountStatus::Destroyed;
        let (slots, accounts) = speculative_writes(&db);
        assert!(slots.contains(&(contract, slot)));
        assert!(accounts.contains(&contract));
        assert!(accounts.contains(&deleted));

        // 2. `WarmedTx::dirty_trie_keys` includes storage-only contracts even when `accounts`
        // does not list them (because balance/nonce/code did not change).
        let storage_only_contract = Address::from_low_u64_be(0xdef1);
        let slot_key = H256::from_low_u64_be(0x55);
        let mut db2 = GeneralizedDatabase::new(Arc::new(Store));
        db2.tx_reads = Some(TxReads::default());
        let _ = db2.get_account(Address::from_low_u64_be(1));
        db2.tx_reads
            .as_mut()
            .unwrap()
            .slots
            .insert((storage_only_contract, slot_key), U256::zero());
        db2.get_account_mut(storage_only_contract)
            .unwrap()
            .storage
            .insert(slot_key, U256::from(9));
        let prewarm_env = PrewarmHeaderEnv::from_header(&header(), U256::one());
        let tx_unwarmed = signed_call(0x35, storage_only_contract, 50_000);
        let tx_unwarmed_hash = tx_unwarmed.hash(&NativeCrypto);
        let tx_unwarmed_evm_cfg = EVMConfig::new_from_chain_config(&chain_config(), &header());
        let tx_unwarmed_prov = CaptureProvenance::new(
            tx_unwarmed_hash,
            Address::from_low_u64_be(1),
            header().parent_hash,
            chain_config().chain_id,
            &tx_unwarmed_evm_cfg,
            None,
        );
        let w = WarmedTx::capture(
            &mut db2,
            ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
            Address::from_low_u64_be(1),
            header().coinbase,
            U256::zero(),
            true,
            Some(prewarm_env),
            tx_unwarmed_prov,
            &NativeCrypto,
        )
        .expect("captured");
        let (dirty_slots, dirty_accounts) = w.dirty_trie_keys();
        assert_eq!(dirty_slots, vec![(storage_only_contract, slot_key)]);
        assert!(dirty_accounts.contains(&storage_only_contract));

        // 3. `seed_from_prewarmed` + `collect_seeded_unwarmed_trie_keys` (run on the warmer
        // thread) surfaces unwarmed trie keys, and skips them once `mark_trie_warmed_if_covered`
        // covers the capture.
        struct CapSink(usize, usize);
        impl WarmWritesSink for CapSink {
            fn on_event(&self, _: WarmWritesEvent) {}
            fn remaining_budget(&self) -> (usize, usize) {
                (self.0, self.1)
            }
        }
        let map = PrewarmedTxMap::new();
        map.insert(tx_unwarmed_hash, w);
        let slots_a = WarmedTxs::new(1);
        let (seeded_a, hints_a) = slots_a.seed_from_prewarmed_with_trie_hints(
            std::slice::from_ref(&tx_unwarmed),
            &header(),
            &chain_config(),
            &map,
            &NativeCrypto,
        );
        assert_eq!(seeded_a, 1);
        // Verify collection works lock-free even while `slots_a.slots[0]` is held (so Core 0's
        // `try_lock` can never contend with warmer-thread seeded trie collection).
        let _held_slot = slots_a.slots[0].slot.lock().unwrap();
        let (unwarmed_slots, unwarmed_accounts) = slots_a.collect_seeded_unwarmed_trie_keys_at(
            &hints_a,
            header().coinbase,
            0,
            &CapSink(64, 32),
            &|| false,
        );
        drop(_held_slot);
        assert_eq!(unwarmed_slots, vec![(storage_only_contract, slot_key)]);
        assert!(unwarmed_accounts.contains(&storage_only_contract));

        let mut db3 = GeneralizedDatabase::new(Arc::new(Store));
        db3.tx_reads = Some(TxReads::default());
        db3.tx_reads
            .as_mut()
            .unwrap()
            .slots
            .insert((storage_only_contract, slot_key), U256::zero());
        db3.get_account_mut(storage_only_contract)
            .unwrap()
            .storage
            .insert(slot_key, U256::from(9));
        let w2 = WarmedTx::capture(
            &mut db3,
            ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
            Address::from_low_u64_be(1),
            header().coinbase,
            U256::zero(),
            true,
            Some(prewarm_env),
            tx_unwarmed_prov,
            &NativeCrypto,
        )
        .expect("captured");
        let h = tx_unwarmed.hash(&NativeCrypto);
        let dirty_handle = map
            .insert_returning_dirty(h, w2, true)
            .expect("track_dirty=true returns weak handle");
        let mut handles = vec![dirty_handle.clone()];
        // Verify `mark_weak_if_covered_and_retain` runs completely lock-free even while
        // `map.inner` is held (so `newPayload` seeding can never be blocked by idle-slot
        // coverage marking).
        let _held_map = map.inner.lock().unwrap();
        // Partial coverage (account walked, slot missing) must NOT mark the capture `trie_warmed`.
        let mut walked_slots = SeededHashSet::default();
        let mut walked_accounts = SeededHashSet::default();
        walked_accounts.insert(storage_only_contract);
        PrewarmDirtyKeys::mark_weak_if_covered_at_and_retain(
            &mut handles,
            &walked_slots,
            &walked_accounts,
            0,
            &|| false,
        );
        assert_eq!(handles.len(), 1);
        assert!(!dirty_handle.upgrade().unwrap().is_trie_warmed());
        // Full coverage marks the capture `trie_warmed` lock-free and prunes the covered handle.
        walked_slots.insert((storage_only_contract, slot_key));
        PrewarmDirtyKeys::mark_weak_if_covered_at_and_retain(
            &mut handles,
            &walked_slots,
            &walked_accounts,
            0,
            &|| false,
        );
        assert!(handles.is_empty());
        assert!(dirty_handle.upgrade().unwrap().is_trie_warmed());
        drop(_held_map);
        let slots_b = WarmedTxs::new(1);
        let (seeded_b, hints_b) = slots_b.seed_from_prewarmed_with_trie_hints(
            std::slice::from_ref(&tx_unwarmed),
            &header(),
            &chain_config(),
            &map,
            &NativeCrypto,
        );
        assert_eq!(seeded_b, 1);
        let (warmed_slots, warmed_accounts) = slots_b.collect_seeded_unwarmed_trie_keys_at(
            &hints_b,
            header().coinbase,
            0,
            &CapSink(64, 32),
            &|| false,
        );
        assert!(warmed_slots.is_empty());
        // `w2` had a nonzero priority-fee credit (coinbase_before = 0), so
        // `collect_seeded_unwarmed_trie_keys_at` skips the already-warmed contract while still
        // surfacing the actual block's `header.coinbase`.
        assert_eq!(warmed_accounts, vec![header().coinbase]);
        // Advancing the trie commit generation invalidates idle coverage so seeded fallback
        // re-surfaces the contract and slot for the newly persisted disk generation.
        let (stale_slots, stale_accounts) = slots_b.collect_seeded_unwarmed_trie_keys_at(
            &hints_b,
            header().coinbase,
            2,
            &CapSink(64, 32),
            &|| false,
        );
        assert_eq!(stale_slots, vec![(storage_only_contract, slot_key)]);
        assert!(stale_accounts.contains(&storage_only_contract));

        // 3b. Partial coverage with one kind covered and >= 64 uncovered keys of the other kind
        // leaves the uncovered bitmap empty; scanning must not panic on word-skip lookups.
        let dirty_many_slots = Arc::new(PrewarmDirtyKeys {
            accounts: vec![storage_only_contract].into_boxed_slice(),
            slots: (0u64..70)
                .map(|i| (storage_only_contract, H256::from_low_u64_be(i + 1)))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            coinbase_credit: U256::zero(),
            idle_coverage: Mutex::new(None),
        });
        let mut only_acct_walked = SeededHashSet::default();
        only_acct_walked.insert(storage_only_contract);
        let empty_slots = SeededHashSet::default();
        assert_eq!(
            dirty_many_slots.mark_idle_coverage_at(&empty_slots, &only_acct_walked, 4, &|| false),
            IdleCoverageMarkOutcome::Partial
        );
        let (unwarmed_many_slots, unwarmed_many_accts) =
            PrewarmDirtyKeys::collect_unwarmed_trie_keys(
                std::slice::from_ref(&dirty_many_slots),
                header().coinbase,
                4,
                &|| (128, 32),
                &|| false,
            );
        assert_eq!(unwarmed_many_slots.len(), 70);
        assert!(unwarmed_many_accts.is_empty());

        let dirty_many_accts = Arc::new(PrewarmDirtyKeys {
            accounts: (0u64..70)
                .map(|i| Address::from_low_u64_be(0x1000 + i))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            slots: vec![(Address::from_low_u64_be(0x1000), slot_key)].into_boxed_slice(),
            coinbase_credit: U256::zero(),
            idle_coverage: Mutex::new(None),
        });
        let mut only_slot_walked = SeededHashSet::default();
        only_slot_walked.insert((Address::from_low_u64_be(0x1000), slot_key));
        let empty_accts = SeededHashSet::default();
        assert_eq!(
            dirty_many_accts.mark_idle_coverage_at(&only_slot_walked, &empty_accts, 6, &|| false),
            IdleCoverageMarkOutcome::Partial
        );
        let (unwarmed_s2, unwarmed_a2) = PrewarmDirtyKeys::collect_unwarmed_trie_keys(
            std::slice::from_ref(&dirty_many_accts),
            header().coinbase,
            6,
            &|| (32, 128),
            &|| false,
        );
        assert!(unwarmed_s2.is_empty());
        assert_eq!(unwarmed_a2.len(), 70);

        // 4. Warm-store speculative trie-path prefetch is gated to `>= 24` fast CPUs so `<= 16`-CPU
        // hosts (`nuc6t`, `s6`, `ccd16`) incur zero CPU theft during warm-store execution, while
        // high-core servers (`>= 24` fast CPUs) and all cold-store blocks emit dirty writes.
        assert!(!warm_store_trie_prefetch_enabled(6));
        assert!(!warm_store_trie_prefetch_enabled(12));
        assert!(!warm_store_trie_prefetch_enabled(16));
        assert!(!warm_store_trie_prefetch_enabled(23));
        assert!(warm_store_trie_prefetch_enabled(24));
        assert!(warm_store_trie_prefetch_enabled(32));

        struct SimpleWriteStore {
            contract: Address,
            code: Code,
        }
        impl Database for SimpleWriteStore {
            fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
                if address == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64).pow(U256::from(20)),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    })
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(chain_config())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(
                &self,
                code_hash: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, DatabaseError> {
                Ok(ethrex_common::types::CodeMetadata {
                    length: if code_hash == self.code.hash {
                        self.code.code().len() as u64
                    } else {
                        0
                    },
                })
            }
        }
        on_a_warm_store(|| {
            // PUSH1 0x09 PUSH1 0x55 SSTORE STOP
            let code = Code::from_bytecode(
                Bytes::from_static(&[0x60, 0x09, 0x60, 0x55, 0x55, 0x00]),
                &NativeCrypto,
            );
            let s_tx = signed_call(0x36, storage_only_contract, 100_000);
            let st = SimpleWriteStore {
                contract: storage_only_contract,
                code,
            };
            let block = Block {
                header: header(),
                body: ethrex_common::types::BlockBody {
                    transactions: vec![s_tx],
                    ommers: Vec::new(),
                    withdrawals: None,
                },
            };
            let emitted_slots: Mutex<Vec<(Address, H256)>> = Mutex::new(Vec::new());
            let flushed = AtomicUsize::new(0);
            let sink = |ev: WarmWritesEvent| match ev {
                WarmWritesEvent::Batch { slots, .. } => {
                    emitted_slots.lock().unwrap().extend(slots);
                }
                WarmWritesEvent::CapturedDirty(_) => {}
                WarmWritesEvent::Flush => {
                    flushed.fetch_add(1, Ordering::Release);
                }
            };
            let cancelled = AtomicBool::new(false);
            let results = WarmedTxs::new(1);
            let expect_warm_emit =
                warm_store_trie_prefetch_enabled(ethrex_common::utils::effective_fast_cpus());
            std::thread::scope(|s| {
                let handle = s.spawn(|| {
                    LEVM::warm_block(
                        &block,
                        Arc::new(st),
                        VMType::L1,
                        &NativeCrypto,
                        &cancelled,
                        Some(&sink),
                        Some(&results),
                        true,
                        None,
                        None,
                    )
                    .unwrap();
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                if expect_warm_emit {
                    while (emitted_slots.lock().unwrap().is_empty()
                        || flushed.load(Ordering::Acquire) == 0)
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::yield_now();
                    }
                } else {
                    while !results.has_warmed(0) && std::time::Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                }
                cancelled.store(true, Ordering::Release);
                results.finish();
                handle.join().unwrap();
            });
            if expect_warm_emit {
                assert!(
                    emitted_slots
                        .lock()
                        .unwrap()
                        .contains(&(storage_only_contract, H256::from_low_u64_be(0x55))),
                    "high-core warm-store Wave-1 must emit dynamically written storage slots"
                );
                assert!(flushed.load(Ordering::Acquire) >= 1);
            } else {
                assert!(
                    emitted_slots.lock().unwrap().is_empty(),
                    "<=16-CPU warm-store Wave-1 must skip mid-exec trie prefetch"
                );
            }
        });
    }

    #[test]
    fn block_tx_cache_binds_decoded_block_by_slice_identity() {
        use ethrex_common::types::{DecodedBlock, DecodedTransaction};

        let tx_a = signed_call(0x51, Address::from_low_u64_be(0x101), 100_000);
        let tx_b = signed_call(0x52, Address::from_low_u64_be(0x102), 100_000);
        let expected_hash_a = tx_a.hash(&NativeCrypto);
        let expected_sender_a = tx_a.sender(&NativeCrypto).unwrap();
        let expected_hash_b = tx_b.hash(&NativeCrypto);
        let expected_sender_b = tx_b.sender(&NativeCrypto).unwrap();
        assert_ne!(expected_sender_a, expected_sender_b);

        let decoded_a =
            DecodedTransaction::decode_canonical(&tx_a.encode_canonical_to_vec(), &NativeCrypto)
                .unwrap();
        let decoded_block = Arc::new(DecodedBlock::new(header(), vec![decoded_a], vec![], None));
        let cache = BlockTxCache::for_decoded_block(Arc::clone(&decoded_block));

        let bound_txs = &decoded_block.block().body.transactions;
        assert_eq!(
            cache.tx_hash_at(bound_txs, 0, &NativeCrypto),
            expected_hash_a
        );
        assert_eq!(
            cache.tx_sender_at(bound_txs, 0, &NativeCrypto).unwrap(),
            expected_sender_a
        );

        // Passing a different slice (even of identical length) MUST bypass both the bound
        // `DecodedBlock` hints and cached per-slot sender/hash cells.
        let other_txs = [tx_b];
        assert_eq!(
            cache.tx_hash_at(&other_txs, 0, &NativeCrypto),
            expected_hash_b
        );
        assert_eq!(
            cache.tx_sender_at(&other_txs, 0, &NativeCrypto).unwrap(),
            expected_sender_b
        );
    }

    #[test]
    fn block_tx_cache_memoizes_native_hash_for_opt_out_decoded_block() {
        use ethrex_common::types::{DecodedBlock, DecodedTransaction};

        #[derive(Debug)]
        struct OptOutCrypto;
        impl Crypto for OptOutCrypto {
            fn keccak256(&self, _input: &[u8]) -> [u8; 32] {
                [0xdd; 32]
            }
            fn is_native_crypto(&self) -> bool {
                false
            }
            fn uses_global_recovery_cache(&self) -> bool {
                false
            }
        }

        let tx = signed_call(0x55, Address::from_low_u64_be(0x105), 100_000);
        let expected_native_hash = tx.hash(&NativeCrypto);
        let decoded =
            DecodedTransaction::decode_canonical(&tx.encode_canonical_to_vec(), &OptOutCrypto)
                .unwrap();
        let decoded_block = Arc::new(DecodedBlock::new(header(), vec![decoded], vec![], None));
        assert_eq!(decoded_block.sealed_tx_hash_at(0, &NativeCrypto), None);

        let cache = BlockTxCache::for_decoded_block(Arc::clone(&decoded_block));
        let txs = &decoded_block.block().body.transactions;
        assert!(cache.slots[0].tx_hash.get().is_none());
        assert_eq!(
            cache.tx_hash_at(txs, 0, &NativeCrypto),
            expected_native_hash
        );
        assert_eq!(
            cache.slots[0].tx_hash.get().copied(),
            Some(expected_native_hash),
            "BlockTxCache must memoize native hashes in its OnceLock slot when DecodedBlock has no hint"
        );
        // Opt-out providers must remain uncached and continue observing their custom digest.
        assert_eq!(
            cache.tx_hash_at(txs, 0, &OptOutCrypto),
            H256::repeat_byte(0xdd)
        );
    }

    #[test]
    fn warmed_txs_rejects_cross_block_replay_for_same_sender_and_nonce() {
        let contract_a = Address::from_low_u64_be(0x9001);
        let contract_b = Address::from_low_u64_be(0x9002);
        let slot_key = H256::from_low_u64_be(0x01);
        // contract_a: PUSH1 0x11 PUSH1 0x01 SSTORE STOP
        let code_a = Code::from_bytecode(
            Bytes::from_static(&[0x60, 0x11, 0x60, 0x01, 0x55, 0x00]),
            &NativeCrypto,
        );
        // contract_b: PUSH1 0x22 PUSH1 0x01 SSTORE STOP
        let code_b = Code::from_bytecode(
            Bytes::from_static(&[0x60, 0x22, 0x60, 0x01, 0x55, 0x00]),
            &NativeCrypto,
        );
        // Two distinct transactions from the EXACT same sender key and nonce (0), writing
        // different values to different contracts.
        let tx_a = signed_call(0x61, contract_a, 100_000);
        let tx_b = signed_call(0x61, contract_b, 100_000);
        assert_eq!(
            tx_a.sender(&NativeCrypto).unwrap(),
            tx_b.sender(&NativeCrypto).unwrap()
        );
        assert_eq!(tx_a.nonce(), tx_b.nonce());

        struct TwoContractStore {
            contract_a: Address,
            code_a: Code,
            contract_b: Address,
            code_b: Code,
        }
        impl Database for TwoContractStore {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.contract_a {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: self.code_a.hash,
                    })
                } else if addr == self.contract_b {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: self.code_b.hash,
                    })
                } else {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64).pow(U256::from(20)),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    })
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(ethrex_common::types::ChainConfig {
                    chain_id: 1,
                    london_block: Some(0),
                    shanghai_time: Some(0),
                    ..Default::default()
                })
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code_a.hash {
                    Ok(self.code_a.clone())
                } else if code_hash == self.code_b.hash {
                    Ok(self.code_b.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(
                &self,
                code_hash: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, DatabaseError> {
                let length = if code_hash == self.code_a.hash {
                    self.code_a.code().len() as u64
                } else if code_hash == self.code_b.hash {
                    self.code_b.code().len() as u64
                } else {
                    0
                };
                Ok(ethrex_common::types::CodeMetadata { length })
            }
        }

        let store: Arc<dyn Database> = Arc::new(TwoContractStore {
            contract_a,
            code_a,
            contract_b,
            code_b,
        });
        let block_a = Arc::new(Block {
            header: header(),
            body: ethrex_common::types::BlockBody {
                transactions: vec![tx_a],
                ommers: Vec::new(),
                withdrawals: None,
            },
        });
        let block_b = Arc::new(Block {
            header: header(),
            body: ethrex_common::types::BlockBody {
                transactions: vec![tx_b],
                ommers: Vec::new(),
                withdrawals: None,
            },
        });

        let warm_slot0 = |block: &Block, warmed: &WarmedTxs| {
            let cancelled = AtomicBool::new(false);
            std::thread::scope(|s| {
                let handle = s.spawn(|| {
                    LEVM::warm_block_with_tx_cache(
                        block,
                        store.clone(),
                        VMType::L1,
                        &NativeCrypto,
                        &cancelled,
                        None,
                        None,
                        Some(warmed),
                        None,
                        false,
                        None,
                        None,
                    )
                    .unwrap();
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while warmed.slots[0].slot.lock().unwrap().tx.is_none()
                    && std::time::Instant::now() < deadline
                {
                    std::thread::yield_now();
                }
                cancelled.store(true, Ordering::Release);
                warmed.finish();
                handle.join().unwrap();
            });
            assert!(warmed.slots[0].slot.lock().unwrap().tx.is_some());
        };

        // Case 1: Bound `WarmedTxs::new_with_tx_cache` for block A passed to execute block B.
        let cache_a = Arc::new(BlockTxCache::for_block(Arc::clone(&block_a)));
        let mut bound_warmed = WarmedTxs::new_with_tx_cache(1, cache_a);
        bound_warmed.set_parent_store(&store);
        warm_slot0(&block_a, &bound_warmed);

        // Warming block B with block A's bound `WarmedTxs` must ignore the mismatched container
        // (returning immediately without Wave-2 waiting or touching slot 0).
        let cancelled = AtomicBool::new(false);
        LEVM::warm_block_with_tx_cache(
            &block_b,
            store.clone(),
            VMType::L1,
            &NativeCrypto,
            &cancelled,
            None,
            None,
            Some(&bound_warmed),
            None,
            false,
            None,
            None,
        )
        .unwrap();

        let mut db_b = GeneralizedDatabase::new(store.clone());
        let (merkle_tx_b, _merkle_rx_b) = std::sync::mpsc::channel();
        let queue_len = AtomicUsize::new(0);
        LEVM::execute_block_pipeline_with_tx_cache(
            &block_b,
            &mut db_b,
            VMType::L1,
            Some(merkle_tx_b),
            &queue_len,
            &NativeCrypto,
            None,
            false,
            None,
            Some(&bound_warmed),
            None,
        )
        .unwrap();
        assert_eq!(
            db_b.current_accounts_state
                .get(&contract_b)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::from(0x22),
            "bound WarmedTxs from block A must not replay into block B"
        );
        assert_eq!(
            db_b.current_accounts_state
                .get(&contract_a)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::zero(),
            "block A's writes must not leak into block B"
        );

        // Detaching `tx_cache` permanently prevents reusing the previously bound container.
        bound_warmed.detach_tx_cache();
        assert!(!bound_warmed.matches_block(&block_a.header, &block_a.body.transactions));

        // Case 2: Unbound `WarmedTxs::new(1)` warmed for block A and passed to execute block B.
        let unbound_warmed = WarmedTxs::new(1);
        unbound_warmed.set_parent_store(&store);
        warm_slot0(&block_a, &unbound_warmed);

        let mut db_b2 = GeneralizedDatabase::new(store);
        let (merkle_tx_b2, _merkle_rx_b2) = std::sync::mpsc::channel();
        LEVM::execute_block_pipeline(
            &block_b,
            &mut db_b2,
            VMType::L1,
            Some(merkle_tx_b2),
            &queue_len,
            &NativeCrypto,
            None,
            false,
            None,
            Some(&unbound_warmed),
        )
        .unwrap();
        assert_eq!(
            db_b2
                .current_accounts_state
                .get(&contract_b)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::from(0x22),
            "unbound WarmedTxs from block A must not replay into block B"
        );
        assert_eq!(
            db_b2
                .current_accounts_state
                .get(&contract_a)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::zero(),
            "block A's writes must not leak into block B via unbound WarmedTxs"
        );
    }

    #[test]
    fn block_tx_cache_ignores_poisoned_sender_cache_and_memoizes_signature_errors() {
        let valid_tx = signed_call(0x63, Address::from_low_u64_be(0x1111), 100_000);
        let real_sender = valid_tx.sender(&NativeCrypto).unwrap();
        let poisoned_sender = Address::repeat_byte(0xee);
        assert_ne!(real_sender, poisoned_sender);

        // Clone and poison public `sender_cache` on a raw transaction.
        let mut raw_valid = valid_tx.clone();
        if let Transaction::EIP1559Transaction(ref mut inner) = raw_valid {
            inner.sender_cache = Default::default();
            let _ = inner.sender_cache.set(poisoned_sender);
        }
        // Invalid signature (r=0, s=0) fails ECDSA recovery deterministically.
        let invalid_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_fee_per_gas: 10,
            gas_limit: 21_000,
            to: TxKind::Call(Address::from_low_u64_be(0x2222)),
            ..Default::default()
        });
        let block = Arc::new(Block {
            header: header(),
            body: ethrex_common::types::BlockBody {
                transactions: vec![raw_valid, invalid_tx],
                ommers: Vec::new(),
                withdrawals: None,
            },
        });
        let cache = BlockTxCache::for_block(Arc::clone(&block));
        let txs = &block.body.transactions;

        assert_eq!(
            cache.tx_sender_at(txs, 0, &NativeCrypto).unwrap(),
            real_sender,
            "BlockTxCache must ignore caller-poisoned public sender_cache"
        );

        // Also verify `recover_all_senders` (parallel Rayon path) ignores a poisoned
        // `sender_cache` on a fresh `BlockTxCache` bound to a `SealedBlock` poked through `block()`.
        let sealed = Arc::new(ethrex_common::types::SealedBlock::new(Block {
            header: header(),
            body: ethrex_common::types::BlockBody {
                transactions: vec![valid_tx],
                ommers: Vec::new(),
                withdrawals: None,
            },
        }));
        if let Transaction::EIP1559Transaction(ref inner) = sealed.block().body.transactions[0] {
            let _ = inner.sender_cache.set(poisoned_sender);
        }
        let sealed_cache = BlockTxCache::for_sealed_block(Arc::clone(&sealed));
        let recovered = sealed_cache
            .recover_all_senders(&sealed.block().body.transactions, &NativeCrypto)
            .unwrap();
        assert_eq!(recovered[0].1, real_sender);
        // P2-3: `recover_all_senders` also ignores poisoned `sender_cache` when passed a different
        // slice than the bound block (matching non-Rayon behavior).
        let mut mismatched_tx = sealed.block().body.transactions[0].clone();
        if let Transaction::EIP1559Transaction(ref mut inner) = mismatched_tx {
            inner.sender_cache = Default::default();
            let _ = inner.sender_cache.set(poisoned_sender);
        }
        let mismatched_recovered = sealed_cache
            .recover_all_senders(std::slice::from_ref(&mismatched_tx), &NativeCrypto)
            .unwrap();
        assert_eq!(mismatched_recovered[0].1, real_sender);
        assert_eq!(
            recovered[0].1, real_sender,
            "parallel recover_all_senders must ignore public sender_cache poked after sealing"
        );

        let err1 = cache.tx_sender_at(txs, 1, &NativeCrypto).unwrap_err();
        assert!(
            matches!(cache.slots[1].tx_sender.get(), Some(Err(_))),
            "BlockTxCache must memoize signature recovery errors in its OnceLock slot"
        );
        let err2 = cache.tx_sender_at(txs, 1, &NativeCrypto).unwrap_err();
        assert_eq!(err1.to_string(), err2.to_string());
    }

    #[test]
    fn warmed_tx_provenance_rejects_map_key_reassignment_and_chain_id_mismatch() {
        let contract = Address::from_low_u64_be(0x9010);
        let slot_key = H256::from_low_u64_be(0x01);
        // CHAINID PUSH1 0x01 SSTORE STOP
        let code = Code::from_bytecode(
            Bytes::from_static(&[0x46, 0x60, 0x01, 0x55, 0x00]),
            &NativeCrypto,
        );
        let tx_a = signed_call(0x64, contract, 100_000);
        let tx_b = signed_call(0x64, Address::from_low_u64_be(0x9011), 100_000);
        assert_ne!(tx_a.hash(&NativeCrypto), tx_b.hash(&NativeCrypto));

        struct ChainIdStore {
            chain_id: u64,
            contract: Address,
            code: Code,
        }
        impl Database for ChainIdStore {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64).pow(U256::from(20)),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    })
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(ethrex_common::types::ChainConfig {
                    chain_id: self.chain_id,
                    london_block: Some(0),
                    shanghai_time: Some(0),
                    ..Default::default()
                })
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(
                &self,
                code_hash: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, DatabaseError> {
                let length = if code_hash == self.code.hash {
                    self.code.code().len() as u64
                } else {
                    0
                };
                Ok(ethrex_common::types::CodeMetadata { length })
            }
        }

        // 1. PrewarmedTxMap::insert rejects moving a capture from tx_a's hash to tx_b's hash.
        let map = PrewarmedTxMap::new();
        let store1: Arc<dyn Database> = Arc::new(ChainIdStore {
            chain_id: 1,
            contract,
            code: code.clone(),
        });
        let block = Arc::new(Block {
            header: header(),
            body: ethrex_common::types::BlockBody {
                transactions: vec![tx_a.clone()],
                ommers: Vec::new(),
                withdrawals: None,
            },
        });
        let evm_cfg1 =
            EVMConfig::new_from_chain_config(&store1.get_chain_config().unwrap(), &block.header);
        let prewarm_env = PrewarmHeaderEnv::from_header(&block.header, U256::one());
        let mut cap_db = GeneralizedDatabase::new(store1.clone());
        cap_db.tx_reads = Some(TxReads::default());
        let cap_a = WarmedTx::capture(
            &mut cap_db,
            ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
            tx_a.sender(&NativeCrypto).unwrap(),
            block.header.coinbase,
            U256::zero(),
            true,
            Some(prewarm_env),
            CaptureProvenance::new(
                tx_a.hash(&NativeCrypto),
                tx_a.sender(&NativeCrypto).unwrap(),
                block.header.parent_hash,
                1,
                &evm_cfg1,
                None,
            ),
            &NativeCrypto,
        )
        .unwrap();
        map.insert(tx_a.hash(&NativeCrypto), cap_a);
        let taken = map.take(&tx_a.hash(&NativeCrypto)).unwrap();
        map.insert(tx_b.hash(&NativeCrypto), taken);
        assert!(
            map.is_empty(),
            "PrewarmedTxMap::insert must reject moving a capture under a different transaction hash"
        );

        // 2. Warming a bound block on chain_id=1 and executing the same bound block on chain_id=2
        // must not replay the chain_id=1 result.
        let cache = Arc::new(BlockTxCache::for_block(Arc::clone(&block)));
        let warmed_txs = WarmedTxs::new_with_tx_cache(1, cache);
        warmed_txs.set_parent_store(&store1);
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|s| {
            let handle = s.spawn(|| {
                LEVM::warm_block_with_tx_cache(
                    &block,
                    store1.clone(),
                    VMType::L1,
                    &NativeCrypto,
                    &cancelled,
                    None,
                    None,
                    Some(&warmed_txs),
                    None,
                    false,
                    None,
                    None,
                )
                .unwrap();
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while warmed_txs.slots[0].slot.lock().unwrap().tx.is_none()
                && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            cancelled.store(true, Ordering::Release);
            warmed_txs.finish();
            handle.join().unwrap();
        });
        assert!(warmed_txs.slots[0].slot.lock().unwrap().tx.is_some());
        // P2-2: Verify Wave-1 capture retained the original unwrapped parent store identity so
        // non-conflicting same-store replay keeps its zero-lookup fast path.
        assert!(
            warmed_txs.slots[0]
                .slot
                .lock()
                .unwrap()
                .tx
                .as_ref()
                .unwrap()
                .base_parent_store
                .as_ref()
                .is_some_and(|s| s.matches(&store1)),
            "Wave-1 capture must retain original unwrapped parent_store identity"
        );

        let store2: Arc<dyn Database> = Arc::new(ChainIdStore {
            chain_id: 2,
            contract,
            code,
        });
        let mut db2 = GeneralizedDatabase::new(store2);
        let (merkle_tx, _merkle_rx) = std::sync::mpsc::channel();
        let queue_len = AtomicUsize::new(0);
        LEVM::execute_block_pipeline_with_tx_cache(
            &block,
            &mut db2,
            VMType::L1,
            Some(merkle_tx),
            &queue_len,
            &NativeCrypto,
            None,
            false,
            None,
            Some(&warmed_txs),
            None,
        )
        .unwrap();
        assert_eq!(
            db2.current_accounts_state
                .get(&contract)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::from(2),
            "CHAINID-dependent capture warmed on chain_id=1 must not replay on chain_id=2"
        );

        // 3. Unbound replay rejects a cloned header whose timestamp changed (even with a copied
        // stale `header.hash` OnceCell) and rejects L2 captures during L1 execution.
        let ts_contract = Address::from_low_u64_be(0x9020);
        // TIMESTAMP PUSH1 0x01 SSTORE STOP
        let ts_code = Code::from_bytecode(
            Bytes::from_static(&[0x42, 0x60, 0x01, 0x55, 0x00]),
            &NativeCrypto,
        );
        let ts_tx = signed_call(0x65, ts_contract, 100_000);
        let ts_store: Arc<dyn Database> = Arc::new(ChainIdStore {
            chain_id: 1,
            contract: ts_contract,
            code: ts_code,
        });
        let h1 = header();
        let _ = h1.hash(); // Populate `OnceCell` before cloning.
        let mut h2 = h1.clone();
        h2.timestamp += 12; // Same fork, stale copied `h2.hash` OnceCell!
        assert_eq!(h1.hash(), h2.hash());
        let block_h1 = Block {
            header: h1,
            body: ethrex_common::types::BlockBody {
                transactions: vec![ts_tx.clone()],
                ommers: Vec::new(),
                withdrawals: None,
            },
        };
        let block_h2 = Block {
            header: h2,
            body: ethrex_common::types::BlockBody {
                transactions: vec![ts_tx],
                ommers: Vec::new(),
                withdrawals: None,
            },
        };

        // Warming in VMType::L2 must not publish any reusable L1 capture, and WarmingStore must
        // refuse reads immediately once the block cancel flag is raised even without WarmedTxs.
        let l2_warmed = WarmedTxs::new(1);
        let cancel_arc = Arc::new(AtomicBool::new(false));
        LEVM::warm_block_with_tx_cache(
            &block_h1,
            ts_store.clone(),
            VMType::L2(ethrex_common::types::fee_config::FeeConfig::default()),
            &NativeCrypto,
            &cancel_arc,
            Some(Arc::clone(&cancel_arc)),
            None,
            Some(&l2_warmed),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert!(
            l2_warmed.slots[0].slot.lock().unwrap().tx.is_none(),
            "L2 warming must not publish reusable L1 captures"
        );
        let wrapped_l2 =
            WarmingStore::wrap_with_cancel(ts_store.clone(), None, Some(Arc::clone(&cancel_arc)));
        assert!(wrapped_l2.get_account_state(ts_contract).is_ok());
        cancel_arc.store(true, Ordering::Release);
        assert!(
            wrapped_l2.get_account_state(ts_contract).is_err(),
            "WarmingStore must refuse reads once cancelled even when WarmedTxs is None"
        );

        // Warming in L1 for `h1` and executing `h2` (edited timestamp, stale copied `header.hash`)
        // must NOT replay `h1`'s timestamp.
        let ts_warmed = WarmedTxs::new(1);
        ts_warmed.set_parent_store(&ts_store);
        let ts_cancelled = AtomicBool::new(false);
        std::thread::scope(|s| {
            let handle = s.spawn(|| {
                LEVM::warm_block(
                    &block_h1,
                    ts_store.clone(),
                    VMType::L1,
                    &NativeCrypto,
                    &ts_cancelled,
                    None,
                    Some(&ts_warmed),
                    false,
                    None,
                    None,
                )
                .unwrap();
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while ts_warmed.slots[0].slot.lock().unwrap().tx.is_none()
                && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            ts_cancelled.store(true, Ordering::Release);
            ts_warmed.finish();
            handle.join().unwrap();
        });
        assert!(ts_warmed.slots[0].slot.lock().unwrap().tx.is_some());

        let mut db_ts = GeneralizedDatabase::new(ts_store);
        let (merkle_tx_ts, _merkle_rx_ts) = std::sync::mpsc::channel();
        LEVM::execute_block_pipeline(
            &block_h2,
            &mut db_ts,
            VMType::L1,
            Some(merkle_tx_ts),
            &queue_len,
            &NativeCrypto,
            None,
            false,
            None,
            Some(&ts_warmed),
        )
        .unwrap();
        assert_eq!(
            db_ts
                .current_accounts_state
                .get(&ts_contract)
                .and_then(|a| a.storage.get(&slot_key))
                .copied()
                .unwrap_or_default(),
            U256::from(block_h2.header.timestamp),
            "unbound replay must reject cloned header with mutated timestamp even when header.hash OnceCell is stale"
        );

        // 4. Prewarm seeding rejects captures from a different `parent_hash`, and `holds()`
        // rejects captures whose observed `BLOCKHASH` disagrees with the execution database.
        let mut sibling_header = header();
        sibling_header.parent_hash = H256::repeat_byte(0x99);
        let parent_map = PrewarmedTxMap::new();
        let mut cap_db2 = GeneralizedDatabase::new(store1.clone());
        cap_db2.tx_reads = Some(TxReads::default());
        cap_db2
            .tx_reads
            .as_mut()
            .unwrap()
            .observe_block_hash(99, 100, H256::repeat_byte(0x44));
        let cap_bh = WarmedTx::capture(
            &mut cap_db2,
            ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
            tx_a.sender(&NativeCrypto).unwrap(),
            block.header.coinbase,
            U256::zero(),
            true,
            Some(prewarm_env),
            CaptureProvenance::new(
                tx_a.hash(&NativeCrypto),
                tx_a.sender(&NativeCrypto).unwrap(),
                block.header.parent_hash,
                1,
                &evm_cfg1,
                None,
            ),
            &NativeCrypto,
        )
        .unwrap();
        assert!(
            !cap_bh
                .holds(
                    &GeneralizedDatabase::new(store1.clone()),
                    &tx_a,
                    &block.header,
                    U256::one(),
                    false,
                )
                .unwrap(),
            "holds() must reject capture when observed BLOCKHASH disagrees with execution db.store"
        );
        // P1-3: Even when `same_parent_store == true` and `cap_bh` was captured with
        // `base_is_parent_store == true` on `store1`, `holds()` MUST still validate `BLOCKHASH`
        // and MUST NOT skip store checks when executed against a different database instance.
        let store1_b: Arc<dyn Database> = Arc::new(ChainIdStore {
            chain_id: 1,
            contract: ts_contract,
            code: Code::default(),
        });
        assert!(
            !cap_bh
                .holds(
                    &GeneralizedDatabase::new(store1_b),
                    &tx_a,
                    &block.header,
                    U256::one(),
                    true,
                )
                .unwrap(),
            "holds() must reject mismatched BLOCKHASH even when same_parent_store is true"
        );
        parent_map.insert(tx_a.hash(&NativeCrypto), cap_bh);
        let sibling_slots = WarmedTxs::new(1);
        let seeded_sibling = sibling_slots.seed_from_prewarmed(
            std::slice::from_ref(&tx_a),
            &sibling_header,
            &store1.get_chain_config().unwrap(),
            &parent_map,
            &NativeCrypto,
        );
        assert_eq!(
            seeded_sibling, 0,
            "seed_from_prewarmed must reject a capture produced under a different parent_hash"
        );

        // P2-2: Inconsistent repeated BLOCKHASH reads on a mutable custom Database must mark
        // the capture ineligible for replay (`WarmedTx::capture` returns `None`).
        let mut inconsistent_db = GeneralizedDatabase::new(store1.clone());
        inconsistent_db.tx_reads = Some(TxReads::default());
        {
            let reads = inconsistent_db.tx_reads.as_mut().unwrap();
            reads.observe_block_hash(99, 100, H256::repeat_byte(0x44));
            reads.observe_block_hash(99, 100, H256::repeat_byte(0x55));
        }
        let rejected = WarmedTx::capture(
            &mut inconsistent_db,
            ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
            tx_a.sender(&NativeCrypto).unwrap(),
            block.header.coinbase,
            U256::zero(),
            true,
            Some(prewarm_env),
            CaptureProvenance::new(
                tx_a.hash(&NativeCrypto),
                tx_a.sender(&NativeCrypto).unwrap(),
                block.header.parent_hash,
                1,
                &evm_cfg1,
                None,
            ),
            &NativeCrypto,
        );
        assert!(
            rejected.is_none(),
            "inconsistent repeated BLOCKHASH reads must make capture ineligible for replay"
        );

        // P2-1: Passing a mismatched `BlockTxCache` (bound to a cloned block) into
        // `execute_block_pipeline_with_tx_cache` must still bypass poisoned public `sender_cache`
        // rather than dropping `tx_cache` to `None`.
        let mut cloned_block = (*block).clone();
        let mismatched_cache = BlockTxCache::for_block(Arc::clone(&block));
        let mut poisoned_tx = tx_a;
        if let Transaction::EIP1559Transaction(ref mut inner) = poisoned_tx {
            inner.sender_cache = Default::default();
            let _ = inner.sender_cache.set(Address::repeat_byte(0xdd));
        }
        cloned_block.body.transactions = vec![poisoned_tx];
        let mut exec_db = GeneralizedDatabase::new(store1.clone());
        let exec_res = LEVM::execute_block_pipeline_with_tx_cache(
            &cloned_block,
            &mut exec_db,
            VMType::L1,
            None,
            &AtomicUsize::new(0),
            &NativeCrypto,
            None,
            false,
            None,
            None,
            Some(&mismatched_cache),
        );
        // Execution fails with insufficient funds for the REAL sender (not the poisoned 0xdd
        // address) or succeeds without crediting/touching 0xdd; verify the real sender was used.
        assert!(
            !exec_db
                .current_accounts_state
                .contains_key(&Address::repeat_byte(0xdd)),
            "mismatched BlockTxCache must never fall back to poisoned public sender_cache (res={exec_res:?})"
        );
    }
}
