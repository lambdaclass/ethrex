//! `eth_simulateV1` simulation engine.
//!
//! Executes a chain of simulated blocks on top of a base block without
//! committing anything: state chains across blocks through a cumulative
//! [`SimulationOverlay`], per-block state roots come from tries of the base block's state
//! changed in memory by each block in turn (see [`SimulatedStateRoots`]), or on inline-Merkle
//! storage from a private branch of the base block taking each block's changes (see
//! [`BlockChanges::block_updates`]), and each simulated block is assembled with real
//! transaction/receipt roots so the response matches `eth_getBlockByHash` output.

use std::collections::{BTreeMap, hash_map};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{
        DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_TRIE_HASH, GAS_PER_BLOB,
        TX_MAX_GAS_LIMIT_AMSTERDAM,
    },
    seeded_hash::SeededHashMap,
    types::{
        AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, ChainConfig, EIP1559Transaction,
        EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, ELASTICITY_MULTIPLIER, Fork,
        GenericTransaction, LegacyTransaction, Log, Receipt, Transaction, TxKind, Withdrawal,
        calc_excess_blob_gas, calculate_base_fee_per_gas, compute_receipts_root_and_logs_bloom,
        compute_transactions_root, compute_withdrawals_root, requests::compute_requests_hash,
        tx_fields::AuthorizationTuple,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    StateView, Store,
    api::{InlineMerkleV2PreviewBranch, PreviewChainBlock},
    error::StoreError,
    hash_address, hash_key,
};
use ethrex_trie::Trie;
use ethrex_vm::{
    Evm, ExecutionReport, ParentHashWrite, SimTxConfig, SimulationTxError, TRACE_TRANSFER_ADDRESS,
    TxResult, TxValidationError, VmDatabase,
    backends::levm::{get_max_allowed_gas_limit, validate_blob_hash_list},
    system_contracts::HISTORY_STORAGE_ADDRESS,
};
use thiserror::Error;

use crate::{
    Blockchain, BlockchainType,
    vm::{
        SharedSimulationOverlay, SimulationOverlay, SimulationVmDatabase, StateOverride,
        StorageMode, StoreVmDatabase, precompile_moves,
    },
};

/// Maximum simulated block height above the base block (geth's
/// `maxSimulateBlocks`). Also the `BLOCKHASH` window, so every simulated block
/// can resolve every other one.
pub const MAX_SIMULATE_BLOCKS: u64 = 256;
/// Timestamp increment for blocks without an explicit `time` override.
const SIMULATED_BLOCK_TIME: u64 = 12;
/// Most bytes one simulation may take to compute its state roots, in the private overlays of an
/// inline-Merkle branch (see [`ethrex_storage::Store::begin_flat_v2_preview_branch`]) or in the
/// tries it changes in memory, so that a request cannot grow the node's memory without bound; a
/// request past it fails.
const SIMULATION_OVERLAY_BYTES: usize = 64 * 1024 * 1024;
/// The least bytes an account, and a storage slot, written by a simulation takes in the tries it
/// changes in memory: a leaf of its own.
const MIN_TRIE_ACCOUNT_BYTES: usize = 128;
const MIN_TRIE_SLOT_BYTES: usize = 160;
/// Most bytes the return data, revert data and logs of all the calls of one simulation may take;
/// a request past it fails.
const SIMULATION_RESULT_BYTES: usize = 64 * 1024 * 1024;

/// One entry of `blockStateCalls`, with overrides already converted to
/// engine-level types by the RPC layer.
#[derive(Clone, Debug, Default)]
pub struct SimulationBlockSpec {
    pub overrides: SimBlockOverrides,
    pub state_overrides: BTreeMap<Address, StateOverride>,
    pub calls: Vec<GenericTransaction>,
}

/// Block overrides for one simulated block. `blobBaseFee` arrives already
/// inverted into `excess_blob_gas` (the RPC layer owns that conversion).
#[derive(Clone, Debug, Default)]
pub struct SimBlockOverrides {
    pub number: Option<u64>,
    pub time: Option<u64>,
    pub gas_limit: Option<u64>,
    pub coinbase: Option<Address>,
    pub prev_randao: Option<ethrex_common::H256>,
    pub base_fee_per_gas: Option<u64>,
    pub excess_blob_gas: Option<u64>,
    pub difficulty: Option<U256>,
    pub withdrawals: Vec<Withdrawal>,
    /// EIP-4788 parent beacon block root. Honored rather than refused because this
    /// engine runs the block's system calls, so the value is written into the
    /// beacon-roots ring buffer and is observable from a simulated contract.
    pub beacon_root: Option<ethrex_common::H256>,
}

#[derive(Clone, Debug)]
pub struct SimulationRequest {
    /// Resolved base block header (its state must be present in the store).
    pub base: BlockHeader,
    pub blocks: Vec<SimulationBlockSpec>,
    pub validation: bool,
    pub trace_transfers: bool,
    /// Cumulative gas allowance across all simulated blocks: the node's RPC gas
    /// cap (`--rpc.gascap`), as geth's `RPCGasCap()`. `0` means no cap.
    pub gas_cap: u64,
    /// Optional cooperative cancellation flag set when the RPC request times out,
    /// checked at block and call boundaries so timed-out simulations stop burning CPU.
    pub cancelled: Option<Arc<AtomicBool>>,
}

/// One simulated block plus its per-call results. `calls` and `senders` are
/// index-aligned with `block.body.transactions`.
#[derive(Clone, Debug)]
pub struct SimulatedBlock {
    pub block: Block,
    /// The hash of `block`'s header.
    pub block_hash: H256,
    /// Receipts with trace-transfer logs already filtered out.
    pub receipts: Vec<Receipt>,
    pub calls: Vec<SimulatedCallResult>,
    /// Call senders; tx objects carry zeroed signatures, so the sender cannot
    /// be recovered from them.
    pub senders: Vec<Address>,
}

#[derive(Clone, Debug)]
pub struct SimulatedCallResult {
    pub success: bool,
    /// Empty on revert; revert data travels in [`SimulatedCallError::Revert`].
    pub return_data: Bytes,
    /// Post-refund gas, what the caller pays (`gasUsed` in the response).
    pub gas_used: u64,
    /// Pre-refund gas (`maxUsedGas` in the response). geth (`settleGas`'s
    /// `peakUsed`) and reth both report `max(pre-refund gas, EIP-7623 calldata
    /// floor)` -- the name is misleading, neither tracks an in-flight peak. This
    /// omits the floor term, so it agrees with both unless the floor binds, where
    /// it over-reports by up to the refund. Amsterdam folds the floor into
    /// `gas_used` already; pre-Amsterdam the report carries no pre-refund figure
    /// (`gas_used == gas_spent`), so closing it needs one surfaced.
    pub max_used_gas: u64,
    /// Interleaved execution + trace-transfer logs; empty for failed calls.
    pub logs: Vec<Log>,
    pub error: Option<SimulatedCallError>,
}

#[derive(Clone, Debug)]
pub enum SimulatedCallError {
    /// REVERT opcode: `output` is the ABI-encoded revert data.
    Revert { output: Bytes },
    /// Any other halt (out of gas, invalid opcode, ...).
    Halt { reason: String },
}

#[derive(Debug, Error)]
pub enum SimulationError {
    #[error("too many blocks")]
    TooManyBlocks,
    #[error("block numbers must be in order: {given} <= {prev}")]
    BlockNumberNotAscending { given: u64, prev: u64 },
    #[error("block timestamps must be in order: {given} <= {prev}")]
    TimestampNotAscending { given: u64, prev: u64 },
    #[error("block gas limit reached: {requested} > {remaining}")]
    BlockGasLimitReached { requested: u64, remaining: u64 },
    #[error("invalid transaction: {0}")]
    InvalidTx(TxValidationError),
    #[error("{0}")]
    InvalidParams(String),
    /// The request needs more of a resource than the node allows one request.
    #[error("client limit exceeded: {0}")]
    ClientLimit(String),
    #[error("internal error: {0}")]
    Internal(String),
}

fn internal(err: impl std::fmt::Display) -> SimulationError {
    SimulationError::Internal(err.to_string())
}

/// A store error as a simulation error: the request ran into a limit when it exhausted the
/// preview branch's overlay budget, anything else is internal.
fn store_error(err: StoreError) -> SimulationError {
    match err {
        StoreError::PreviewOverlayBudgetExceeded { .. } => {
            SimulationError::ClientLimit(err.to_string())
        }
        other => internal(other),
    }
}

/// A block spec with number and timestamp resolved by [`sanitize_blocks`].
#[derive(Debug)]
struct SanitizedBlock {
    spec: SimulationBlockSpec,
    number: u64,
    timestamp: u64,
}

/// Resolve block numbers/timestamps, validate ordering and fill gaps with
/// empty blocks (which are part of the response), mirroring geth's
/// `sanitizeChain`.
fn sanitize_blocks(
    base: &BlockHeader,
    specs: Vec<SimulationBlockSpec>,
) -> Result<Vec<SanitizedBlock>, SimulationError> {
    let mut out = Vec::with_capacity(specs.len());
    let mut prev_number = base.number;
    let mut prev_timestamp = base.timestamp;
    for spec in specs {
        let number = match spec.overrides.number {
            Some(number) => number,
            None => prev_number.checked_add(1).ok_or_else(|| {
                SimulationError::InvalidParams("block number overflow".to_string())
            })?,
        };
        if number <= prev_number {
            return Err(SimulationError::BlockNumberNotAscending {
                given: number,
                prev: prev_number,
            });
        }
        if number - base.number > MAX_SIMULATE_BLOCKS {
            return Err(SimulationError::TooManyBlocks);
        }
        // Every block simulated here is post-merge, where the difficulty is always 0.
        if spec.overrides.difficulty.is_some() {
            return Err(SimulationError::InvalidParams(format!(
                "block {number}: difficulty override is not allowed after the merge"
            )));
        }
        // Fill the gap with empty blocks.
        for gap_number in (prev_number + 1)..number {
            let timestamp = prev_timestamp
                .checked_add(SIMULATED_BLOCK_TIME)
                .ok_or_else(|| {
                    SimulationError::InvalidParams("block timestamp overflow".to_string())
                })?;
            out.push(SanitizedBlock {
                spec: SimulationBlockSpec::default(),
                number: gap_number,
                timestamp,
            });
            prev_timestamp = timestamp;
        }
        let timestamp = match spec.overrides.time {
            Some(time) => {
                if time <= prev_timestamp {
                    return Err(SimulationError::TimestampNotAscending {
                        given: time,
                        prev: prev_timestamp,
                    });
                }
                time
            }
            None => prev_timestamp
                .checked_add(SIMULATED_BLOCK_TIME)
                .ok_or_else(|| {
                    SimulationError::InvalidParams("block timestamp overflow".to_string())
                })?,
        };
        prev_number = number;
        prev_timestamp = timestamp;
        out.push(SanitizedBlock {
            spec,
            number,
            timestamp,
        });
    }
    Ok(out)
}

/// Build a simulated block header from its (possibly simulated) parent, whose hash is
/// `parent_hash`.
///
/// Defaults mirror geth's `makeHeaders`/`processBlock`: coinbase and gas limit are
/// inherited from the parent, prevRandao defaults to zero, the base fee is computed
/// per EIP-1559 only with `validation: true` (zero otherwise, so zero-priced calls
/// run like `eth_call`), and the blob fee market rolls forward in both modes.
/// Difficulty defaults to zero rather than to the parent's: geth inherits it and then
/// zeroes it for a post-merge block, so that post-merge forks are recognized as
/// active, and every chain this engine can simulate is post-merge.
fn make_sim_header(
    parent: &BlockHeader,
    parent_hash: H256,
    sanitized: &SanitizedBlock,
    chain_config: &ChainConfig,
    validation: bool,
) -> Result<BlockHeader, SimulationError> {
    let overrides = &sanitized.spec.overrides;
    let number = sanitized.number;
    let timestamp = sanitized.timestamp;
    let fork = chain_config.fork(timestamp);
    let gas_limit = overrides.gas_limit.unwrap_or(parent.gas_limit);

    let base_fee_per_gas = match overrides.base_fee_per_gas {
        Some(base_fee) => Some(base_fee),
        None if parent.base_fee_per_gas.is_some() => {
            if validation {
                // The parent's own gas limit neutralizes the child-vs-parent
                // gas-limit bound check, which geth does not apply here.
                calculate_base_fee_per_gas(
                    parent.gas_limit,
                    parent.gas_limit,
                    parent.gas_used,
                    parent.base_fee_per_gas.unwrap_or_default(),
                    ELASTICITY_MULTIPLIER,
                )
            } else {
                Some(0)
            }
        }
        None => None,
    };

    let excess_blob_gas = if chain_config.is_cancun_activated(timestamp) {
        let schedule = chain_config.get_fork_blob_schedule(timestamp);
        Some(match (overrides.excess_blob_gas, schedule) {
            (Some(excess_blob_gas), _) => excess_blob_gas,
            (None, Some(schedule)) if parent.excess_blob_gas.is_some() => {
                calc_excess_blob_gas(parent, schedule, fork).ok_or_else(|| {
                    SimulationError::InvalidParams(format!(
                        "block {number} has no valid excess blob gas after its parent"
                    ))
                })?
            }
            _ => 0,
        })
    } else {
        None
    };

    Ok(BlockHeader {
        parent_hash,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: overrides.coinbase.unwrap_or(parent.coinbase),
        // state/transactions/receipts roots, bloom and gas_used are filled in
        // after execution.
        state_root: parent.state_root,
        transactions_root: *EMPTY_TRIE_HASH,
        receipts_root: *EMPTY_TRIE_HASH,
        difficulty: overrides.difficulty.unwrap_or_default(),
        number,
        gas_limit,
        gas_used: 0,
        timestamp,
        prev_randao: overrides.prev_randao.unwrap_or_default(),
        nonce: 0,
        base_fee_per_gas,
        withdrawals_root: chain_config.is_shanghai_activated(timestamp).then(|| {
            if overrides.withdrawals.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                compute_withdrawals_root(&overrides.withdrawals, &NativeCrypto)
            }
        }),
        blob_gas_used: chain_config.is_cancun_activated(timestamp).then_some(0),
        excess_blob_gas,
        parent_beacon_block_root: chain_config
            .is_cancun_activated(timestamp)
            .then(|| overrides.beacon_root.unwrap_or_default()),
        requests_hash: chain_config
            .is_prague_activated(timestamp)
            .then_some(*DEFAULT_REQUESTS_HASH),
        slot_number: parent.slot_number.map(|slot| slot + 1),
        ..Default::default()
    })
}

/// Materialize a user state override as an [`AccountUpdate`], reading the
/// current effective state through `pre_db` so partial overrides (e.g. only
/// `balance`) keep the other account fields. Overrides are plain state writes, so
/// they become part of the simulated state roots. Only an override that writes state
/// (see [`StateOverride::has_state_write`]) is materialized.
fn state_override_to_update(
    address: Address,
    override_: &StateOverride,
    pre_db: &SimulationVmDatabase<StoreVmDatabase>,
) -> Result<AccountUpdate, SimulationError> {
    let current = pre_db
        .get_account_state(address)
        .map_err(internal)?
        .unwrap_or_default();
    let mut update = AccountUpdate::new(address);
    let code_hash = override_
        .code
        .as_ref()
        .map(|(hash, _)| *hash)
        .unwrap_or(current.code_hash);
    update.info = Some(AccountInfo {
        balance: override_.balance.unwrap_or(current.balance),
        nonce: override_.nonce.unwrap_or(current.nonce),
        code_hash,
    });
    update.code = override_.code.as_ref().map(|(_, code)| code.clone());
    match &override_.storage_mode {
        StorageMode::None => {}
        StorageMode::Replace(map) => {
            update.removed_storage = true;
            update.added_storage = map.iter().map(|(key, value)| (*key, *value)).collect();
        }
        StorageMode::Diff(map) => {
            update.added_storage = map.iter().map(|(key, value)| (*key, *value)).collect();
        }
    }
    Ok(update)
}

/// What one simulated block changed of an account, for [`SimulatedStateRoots`].
#[derive(Debug, Default)]
struct TouchedAccount {
    /// The block cleared the account's accumulated storage.
    cleared: bool,
    /// Slots the block wrote since its last clear of the account, if any.
    written: Vec<H256>,
}

/// The accounts one simulated block changed, merged into the overlay as they come. Seeded: the
/// simulated calls choose these addresses.
#[derive(Debug, Default)]
struct BlockChanges(SeededHashMap<Address, TouchedAccount>);

impl BlockChanges {
    /// Merges `update` into `overlay`, noting what it changed.
    fn merge(&mut self, overlay: &mut SimulationOverlay, update: AccountUpdate) {
        let touched = self.0.entry(update.address).or_default();
        let written: Vec<H256> = update.added_storage.keys().copied().collect();
        if overlay.merge_update_reporting_clear(update) {
            touched.cleared = true;
            touched.written.clear();
        }
        touched.written.extend(written);
    }

    /// Whether the block wrote or cleared storage of `address`.
    fn changes_storage(&self, address: &Address) -> bool {
        let touched = self.0.get(address);
        touched.is_some_and(|touched| touched.cleared || !touched.written.is_empty())
    }

    /// The block's changes as updates of its parent's state, for roots computed one block at a
    /// time: each account the block changed at its final state in `overlay`, its storage
    /// cleared only if this block cleared it, and the slots this block wrote since, at their
    /// final values (zero deleting them). A clear from an earlier block is already part of the
    /// parent's state; repeating it would erase the slots written after it. One update per
    /// account, in no particular order.
    fn block_updates(&self, overlay: &SimulationOverlay) -> Vec<AccountUpdate> {
        let mut updates = Vec::with_capacity(self.0.len());
        for (address, touched) in &self.0 {
            let Some(change) = overlay.get_update(address) else {
                continue;
            };
            if change.removed {
                updates.push(AccountUpdate::removed(*address));
                continue;
            }
            let mut update = AccountUpdate::new(*address);
            update.info = change.info.clone();
            update.removed_storage = touched.cleared;
            update.added_storage = touched
                .written
                .iter()
                .map(|key| {
                    let value = change.added_storage.get(key).copied().unwrap_or_default();
                    (*key, value)
                })
                .collect();
            updates.push(update);
        }
        updates
    }
}

/// The state roots of a chain of simulated blocks, from one state trie of the base block
/// and the storage tries of the accounts the chain changed, opened once over a snapshot
/// and changed in memory block by block. Each block applies only what it changed, so a
/// chain of `B` blocks costs `O(B)` trie updates where re-applying every block's
/// cumulative changes to the base trie costs `O(B²)`. Nothing is written to the database.
///
/// A block's root is the root the cumulative changes would give applied to the base
/// state: an account the block changed is rebuilt from its base state and its
/// cumulative change, as that application does, and its storage trie, kept from block to
/// block, takes the block's writes, or is rebuilt from the cumulative ones when it is
/// first touched or the block cleared it.
struct SimulatedStateRoots {
    base: Arc<StateView>,
    state_trie: Trie,
    /// Each open storage trie with its root, kept so a block that changes an account
    /// but none of its slots reuses the root instead of hashing the trie again.
    storage_tries: rustc_hash::FxHashMap<Address, (Trie, H256)>,
    /// Most bytes the nodes of the tries held in memory may take.
    max_bytes: usize,
    /// The bytes they took when last measured.
    measured_bytes: usize,
    /// The least bytes what was written since takes.
    unmeasured_bytes: usize,
}

/// The least bytes `accounts` accounts and `slots` storage slots written take in tries.
fn least_trie_bytes(accounts: usize, slots: usize) -> usize {
    accounts
        .saturating_mul(MIN_TRIE_ACCOUNT_BYTES)
        .saturating_add(slots.saturating_mul(MIN_TRIE_SLOT_BYTES))
}

/// The error for a simulation that needs more than `limit` bytes for its state roots.
fn overlay_budget_exceeded(limit: usize) -> SimulationError {
    store_error(StoreError::PreviewOverlayBudgetExceeded { limit })
}

impl SimulatedStateRoots {
    /// The tries of state `base_root`, or `None` when the node does not hold it.
    fn open(
        store: &Store,
        base_root: H256,
        max_bytes: usize,
    ) -> Result<Option<Self>, SimulationError> {
        let Some(base) = store.state_view(base_root).map_err(internal)? else {
            return Ok(None);
        };
        Self::over(Arc::new(base), max_bytes).map(Some)
    }

    /// The tries of the state `base` reads, held to `max_bytes` in memory.
    fn over(base: Arc<StateView>, max_bytes: usize) -> Result<Self, SimulationError> {
        let state_trie = base.open_working_state_trie().map_err(internal)?;
        Ok(Self {
            base,
            state_trie,
            storage_tries: Default::default(),
            max_bytes,
            measured_bytes: 0,
            unmeasured_bytes: 0,
        })
    }

    /// Fails when `accounts` more accounts and `slots` more storage slots cannot fit, taking the
    /// least they may.
    fn ensure_rows_fit(&self, accounts: usize, slots: usize) -> Result<(), SimulationError> {
        let least = self
            .measured_bytes
            .saturating_add(self.unmeasured_bytes)
            .saturating_add(least_trie_bytes(accounts, slots));
        if least > self.max_bytes {
            return Err(overlay_budget_exceeded(self.max_bytes));
        }
        Ok(())
    }

    /// Notes an account and `slots` of its storage slots as written, and measures the tries
    /// again, failing if they take too much, once enough was written since they last were: each
    /// write may bring in many times its own size in nodes. Measuring walks every node in memory,
    /// so it is not done at every write.
    fn note_written(&mut self, slots: usize) -> Result<(), SimulationError> {
        self.unmeasured_bytes = self
            .unmeasured_bytes
            .saturating_add(least_trie_bytes(1, slots));
        if self.unmeasured_bytes < self.max_bytes / 512 {
            return Ok(());
        }
        let tries = std::iter::once(&self.state_trie)
            .chain(self.storage_tries.values().map(|(trie, _)| trie));
        let mut bytes = 0usize;
        for trie in tries {
            bytes = trie
                .root
                .estimated_in_memory_bytes_bounded(self.max_bytes.saturating_sub(bytes))
                .map(|trie_bytes| bytes.saturating_add(trie_bytes))
                .ok_or_else(|| overlay_budget_exceeded(self.max_bytes))?;
        }
        self.measured_bytes = bytes;
        self.unmeasured_bytes = 0;
        Ok(())
    }

    /// The root after applying `changes`, one block's, whose cumulative result `overlay`
    /// already holds; `parent_root` when the block changed nothing. Records in `overlay` the
    /// storage root each account the block changed ends with.
    fn apply(
        &mut self,
        overlay: &mut SimulationOverlay,
        changes: &BlockChanges,
        parent_root: H256,
    ) -> Result<H256, SimulationError> {
        if changes.0.is_empty() {
            return Ok(parent_root);
        }
        // Rows the tries already hold cost nothing more, so what they hold is not added.
        let slots = changes.0.values().map(|touched| touched.written.len());
        if least_trie_bytes(changes.0.len(), slots.sum()) > self.max_bytes {
            return Err(overlay_budget_exceeded(self.max_bytes));
        }
        let mut storage_roots = Vec::with_capacity(changes.0.len());
        for (&address, touched) in &changes.0 {
            let Some(change) = overlay.get_update(&address) else {
                continue;
            };
            let hashed_address = hash_address(&address);
            if change.removed {
                self.state_trie.remove(&hashed_address).map_err(internal)?;
                self.storage_tries.remove(&address);
                storage_roots.push((address, *EMPTY_TRIE_HASH));
                continue;
            }
            let mut account = self
                .base
                .account_state(address)
                .map_err(internal)?
                .unwrap_or_default();
            if change.removed_storage {
                account.storage_root = *EMPTY_TRIE_HASH;
            }
            if let Some(info) = &change.info {
                account.nonce = info.nonce;
                account.balance = info.balance;
                account.code_hash = info.code_hash;
            }
            if touched.cleared {
                self.storage_tries.remove(&address);
            }
            let storage_root = match self.storage_tries.entry(address) {
                hash_map::Entry::Occupied(entry) => {
                    let (trie, root) = entry.into_mut();
                    if !touched.written.is_empty() {
                        for key in &touched.written {
                            let value = change.added_storage.get(key).copied().unwrap_or_default();
                            write_slot(trie, key, value)?;
                        }
                        *root = trie.hash_no_commit_sequential(&NativeCrypto);
                    }
                    Some(*root)
                }
                hash_map::Entry::Vacant(entry) if !change.added_storage.is_empty() => {
                    let mut trie = self
                        .base
                        .open_working_storage_trie(
                            H256::from_slice(&hashed_address),
                            account.storage_root,
                        )
                        .map_err(internal)?;
                    for (key, value) in &change.added_storage {
                        write_slot(&mut trie, key, *value)?;
                    }
                    let root = trie.hash_no_commit_sequential(&NativeCrypto);
                    entry.insert((trie, root));
                    Some(root)
                }
                hash_map::Entry::Vacant(_) => None,
            };
            if let Some(storage_root) = storage_root {
                account.storage_root = storage_root;
            }
            storage_roots.push((address, account.storage_root));
            self.state_trie
                .insert(hashed_address, account.encode_to_vec())
                .map_err(internal)?;
            self.note_written(touched.written.len())?;
        }
        for (address, storage_root) in storage_roots {
            overlay.record_storage_root(address, storage_root);
        }
        Ok(self.state_trie.hash_no_commit_sequential(&NativeCrypto))
    }
}

/// Where a simulation's state roots come from, one root step at a time: each block's, and,
/// ahead of it, one for its state overrides when one of them may empty an account's storage
/// (see [`StateOverride::might_empty_storage`]).
enum StateRootSource {
    /// The base state's tries, changed in memory step by step.
    Tries(SimulatedStateRoots),
    /// On inline-Merkle storage, a private branch of the base block taking each step's own
    /// changes (see [`BlockChanges::block_updates`]), pinning the base state for the whole
    /// chain.
    Branch(Box<dyn InlineMerkleV2PreviewBranch>),
    /// The cumulative changes applied to the base block's trie, when no snapshot of the base
    /// state opens. Records no storage roots, so reads fall back to the conservative ones. All
    /// that a simulation wrote takes at most `max_bytes`, taking the least it may.
    Cumulative { base_hash: H256, max_bytes: usize },
    /// Inline-Merkle storage that does not hold the base block: only a step that changes
    /// nothing has a root.
    Unavailable,
}

impl StateRootSource {
    /// Fails with a client limit when state overrides changing `accounts` accounts and writing
    /// `slots` storage slots cannot fit what is left of the memory allowed, checked before their
    /// updates are built.
    fn ensure_overrides_fit(&self, accounts: usize, slots: usize) -> Result<(), SimulationError> {
        match self {
            Self::Branch(branch) => branch.ensure_rows_fit(accounts, slots).map_err(store_error),
            Self::Tries(tries) => tries.ensure_rows_fit(accounts, slots),
            Self::Cumulative { max_bytes, .. }
                if least_trie_bytes(accounts, slots) > *max_bytes =>
            {
                Err(overlay_budget_exceeded(*max_bytes))
            }
            Self::Cumulative { .. } | Self::Unavailable => Ok(()),
        }
    }

    /// The root after `changes`, whose cumulative result `overlay` already holds, applied on
    /// top of `parent_root`; records in `overlay` the storage root each account they changed
    /// ends with, except from [`Self::Cumulative`].
    fn apply(
        &mut self,
        store: &Store,
        overlay: &mut SimulationOverlay,
        changes: &BlockChanges,
        parent_root: H256,
    ) -> Result<H256, SimulationError> {
        if changes.0.is_empty() {
            return Ok(parent_root);
        }
        match self {
            Self::Tries(tries) => tries.apply(overlay, changes, parent_root),
            Self::Branch(branch) => {
                let (root, storage_roots) = branch
                    .apply_block_with_storage_roots(&changes.block_updates(overlay))
                    .map_err(store_error)?;
                for (address, storage_root) in storage_roots {
                    overlay.record_storage_root(address, storage_root);
                }
                Ok(root)
            }
            Self::Cumulative {
                base_hash,
                max_bytes,
            } => {
                let updates = overlay.updates_vec();
                let slots = updates
                    .iter()
                    .map(|update| update.added_storage.len())
                    .sum();
                if least_trie_bytes(updates.len(), slots) > *max_bytes {
                    return Err(overlay_budget_exceeded(*max_bytes));
                }
                Ok(store
                    .apply_account_updates_batch(*base_hash, &updates)
                    .map_err(store_error)?
                    .ok_or_else(|| {
                        SimulationError::Internal("base block state not found".to_string())
                    })?
                    .state_trie_hash)
            }
            Self::Unavailable => Err(SimulationError::Internal(
                "base block state not found".to_string(),
            )),
        }
    }
}

/// The bytes the output and the logs of a call take while its simulation goes on.
fn result_bytes(report: &ExecutionReport) -> usize {
    let logs = report.logs.iter().map(|log| {
        size_of::<Log>()
            .saturating_add(log.topics.len().saturating_mul(size_of::<H256>()))
            .saturating_add(log.data.len())
    });
    logs.fold(report.output.len(), usize::saturating_add)
}

/// Writes `value` to slot `key` of `trie`, a zero removing it.
fn write_slot(trie: &mut Trie, key: &H256, value: U256) -> Result<(), SimulationError> {
    if value.is_zero() {
        trie.remove(&hash_key(key)).map_err(internal)?;
    } else {
        trie.insert(hash_key(key), value.encode_to_vec())
            .map_err(internal)?;
    }
    Ok(())
}

/// Build the real [`Transaction`] for one simulate call, with spec defaults:
/// the variant is chosen by which fields are present (EIP-1559 when nothing
/// disambiguates), the nonce is auto-filled from the live simulated state,
/// missing gas gets the remaining block gas, and the signature is zeroed (the
/// sender is carried out-of-band). Returns `(tx, sender, gas_capped)`.
#[derive(Clone, Copy, Default)]
struct BlockGasTally {
    /// Σ `report.gas_used`: the pre-Amsterdam single budget.
    total: u64,
    regular: u64,
    state: u64,
    validation: bool,
}

impl BlockGasTally {
    /// Accumulate one executed call, splitting it exactly as the payload builder does so a
    /// simulated block's gas matches what building the same block would report.
    fn add(&mut self, report_gas_used: u64, state_gas_used: u64) {
        self.total = self.total.saturating_add(report_gas_used);
        self.state = self.state.saturating_add(state_gas_used);
        self.regular = self
            .regular
            .saturating_add(report_gas_used.saturating_sub(state_gas_used));
    }

    /// The block's `gasUsed` header value: `max(Σregular, Σstate)` from Amsterdam on
    /// (mirroring `PayloadBuildContext::gas_used`), the plain sum before it.
    fn block_gas_used(&self, fork: Fork) -> u64 {
        if fork >= Fork::Amsterdam {
            self.regular.max(self.state)
        } else {
            self.total
        }
    }

    /// Gas available to the next call. Strict calls reserve at most MaxTxGas in the
    /// execution dimension; relaxed calls reserve their full limit there.
    fn remaining(&self, gas_limit: u64, fork: Fork) -> u64 {
        if fork < Fork::Amsterdam {
            return gas_limit.saturating_sub(self.total);
        }
        let regular = self.regular_available(gas_limit);
        let state = self.state_available(gas_limit);
        let available = if regular >= TX_MAX_GAS_LIMIT_AMSTERDAM {
            state
        } else {
            regular.min(state)
        };
        if self.validation {
            available
        } else {
            available.min(regular)
        }
    }

    fn allows(&self, gas: u64, gas_limit: u64, fork: Fork) -> bool {
        if fork < Fork::Amsterdam {
            return gas <= gas_limit.saturating_sub(self.total);
        }
        let regular_contribution = if self.validation {
            gas.min(TX_MAX_GAS_LIMIT_AMSTERDAM)
        } else {
            gas
        };
        regular_contribution <= self.regular_available(gas_limit)
            && gas <= self.state_available(gas_limit)
    }

    fn regular_available(&self, gas_limit: u64) -> u64 {
        gas_limit.saturating_sub(self.regular)
    }

    fn state_available(&self, gas_limit: u64) -> u64 {
        gas_limit.saturating_sub(self.state)
    }
}

/// `gas_capped` marks calls whose gas was clamped by the request-wide cap.
fn build_sim_transaction(
    call: &GenericTransaction,
    header: &BlockHeader,
    chain_id: u64,
    fork: Fork,
    gas_tally: &BlockGasTally,
    budget_remaining: u64,
    evm: &mut ethrex_vm::Evm,
) -> Result<(Transaction, Address, bool), SimulationError> {
    if let Some(call_chain_id) = call.chain_id
        && call_chain_id != chain_id
    {
        return Err(SimulationError::InvalidParams(format!(
            "invalid chain id: got {call_chain_id}, want {chain_id}"
        )));
    }
    if !call.gas_price.is_zero()
        && (call.max_fee_per_gas.is_some() || call.max_priority_fee_per_gas.is_some())
    {
        return Err(SimulationError::InvalidParams(
            "both gasPrice and (maxFeePerGas or maxPriorityFeePerGas) specified".to_string(),
        ));
    }
    validate_blob_hash_list(call, fork).map_err(SimulationError::InvalidTx)?;
    let sender = call.from;
    let nonce = match call.nonce {
        Some(nonce) => nonce,
        None => evm.get_account_nonce(sender).map_err(internal)?,
    };
    let remaining_block_gas = gas_tally.remaining(header.gas_limit, fork);
    let (gas_limit, gas_capped) = match call.gas {
        Some(gas) => {
            if !gas_tally.allows(gas, header.gas_limit, fork) {
                return Err(SimulationError::BlockGasLimitReached {
                    requested: gas,
                    remaining: remaining_block_gas,
                });
            }
            (gas.min(budget_remaining), gas > budget_remaining)
        }
        None => {
            let auto = remaining_block_gas.min(get_max_allowed_gas_limit(header.gas_limit, fork));
            (auto.min(budget_remaining), auto > budget_remaining)
        }
    };

    let access_list = call
        .access_list
        .iter()
        .map(|entry| (entry.address, entry.storage_keys.clone()))
        .collect();
    let require_to = |what: &str| match call.to {
        TxKind::Call(to) => Ok(to),
        TxKind::Create => Err(SimulationError::InvalidParams(format!(
            "{what} transactions cannot create contracts"
        ))),
    };

    let tx = if let Some(authorization_list) = &call.authorization_list {
        Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas_limit,
            to: require_to("EIP-7702")?,
            value: call.value,
            data: call.input.clone(),
            access_list,
            authorization_list: authorization_list
                .iter()
                .map(|auth| Into::<AuthorizationTuple>::into(auth.clone()))
                .collect(),
            ..Default::default()
        })
    } else if !call.blob_versioned_hashes.is_empty() || call.max_fee_per_blob_gas.is_some() {
        Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas: gas_limit,
            to: require_to("blob")?,
            value: call.value,
            data: call.input.clone(),
            access_list,
            max_fee_per_blob_gas: call.max_fee_per_blob_gas.unwrap_or_default(),
            blob_versioned_hashes: call.blob_versioned_hashes.clone(),
            ..Default::default()
        })
    } else if !call.gas_price.is_zero() {
        if call.access_list.is_empty() {
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce,
                gas_price: call.gas_price,
                gas: gas_limit,
                to: call.to.clone(),
                value: call.value,
                data: call.input.clone(),
                ..Default::default()
            })
        } else {
            Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id,
                nonce,
                gas_price: call.gas_price,
                gas_limit,
                to: call.to.clone(),
                value: call.value,
                data: call.input.clone(),
                access_list,
                ..Default::default()
            })
        }
    } else {
        // Spec default: type 0x2.
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: call.max_priority_fee_per_gas.unwrap_or_default(),
            max_fee_per_gas: call.max_fee_per_gas.unwrap_or_default(),
            gas_limit,
            to: call.to.clone(),
            value: call.value,
            data: call.input.clone(),
            access_list,
            ..Default::default()
        })
    };
    Ok((tx, sender, gas_capped))
}

/// How a simulation runs its blocks. Every strategy gives the same answer:
/// [`Self::BLOCK_BY_BLOCK`] is the plain one, which the others are tested against and an L2,
/// whose fees and hooks they do not account for, always takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Strategy {
    /// One EVM runs every block, keeping what it has cached of the state, rather than a new
    /// one for each.
    keeps_evm: bool,
    /// System calls to canonical contracts do not go through the interpreter.
    native_system_contracts: bool,
    /// On inline-Merkle storage, a block runs before the state roots of the ones before it are
    /// computed, for the branch to compute the roots of many blocks at once. Needs
    /// [`Self::native_system_contracts`], which foretell where a block stores its parent's
    /// hash.
    runs_ahead: bool,
}

impl Strategy {
    const BLOCK_BY_BLOCK: Self = Self {
        keeps_evm: false,
        native_system_contracts: false,
        runs_ahead: false,
    };
    const FASTEST: Self = Self {
        keeps_evm: true,
        native_system_contracts: true,
        runs_ahead: true,
    };

    fn of(blockchain_type: &BlockchainType) -> Self {
        match blockchain_type {
            BlockchainType::L1 => Self::FASTEST,
            BlockchainType::L2(_) => Self::BLOCK_BY_BLOCK,
        }
    }
}

/// What a simulation did to run its blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RunStats {
    /// EVMs created.
    evms: usize,
    /// Blocks run, for good, before their parents' hashes were known.
    blocks_ahead: usize,
    /// Blocks run again because they looked for a hash that was not known.
    reruns: usize,
}

/// The flag that cancels a request, if it has one.
#[derive(Clone, Debug, Default)]
struct Cancellation(Option<Arc<AtomicBool>>);

impl Cancellation {
    fn is_set(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn check(&self) -> Result<(), SimulationError> {
        if self.is_set() {
            return Err(timed_out());
        }
        Ok(())
    }
}

fn timed_out() -> SimulationError {
    SimulationError::Internal("eth_simulateV1 timeout".to_string())
}

/// What running one block gave, before any of it is part of the simulation.
struct BlockRun {
    /// Complete but for the state root, the roots and bloom of the transactions and receipts,
    /// and, for a block run ahead of it, the parent's hash.
    header: BlockHeader,
    transactions: Vec<Transaction>,
    senders: Vec<Address>,
    receipts: Vec<Receipt>,
    calls: Vec<SimulatedCallResult>,
    updates: Vec<AccountUpdate>,
    budget_remaining: u64,
    result_bytes_left: usize,
}

/// A block that ran and whose state root, and so its hash and its child's `parentHash`, are
/// still to be computed. Its header must not be hashed before.
struct UnsealedBlock {
    block: Block,
    receipts: Vec<Receipt>,
    calls: Vec<SimulatedCallResult>,
    senders: Vec<Address>,
    /// The block's own changes (see [`BlockChanges::block_updates`]), except for the write of
    /// its parent's hash at `parent_hash_slot` when it ran ahead of it.
    updates: Vec<AccountUpdate>,
    parent_hash_slot: Option<(Address, H256)>,
}

/// An `eth_simulateV1` request being run.
///
/// Each block goes through [`Self::add_block`], and those left without a state root through
/// [`Self::seal`]. On inline-Merkle storage a block may run ahead: its parent ran, but has no
/// state root yet and so no hash. Execution can only tell in two ways, `BLOCKHASH` and the
/// EIP-2935 contract, whose slot for the parent is left unwritten. A block that uses either is
/// noticed ([`SharedSimulationOverlay::take_unknown_hash_read`]), thrown away, and run again
/// once the blocks before it are sealed.
struct Simulation<'a> {
    blockchain: &'a Blockchain,
    strategy: Strategy,
    stats: RunStats,
    chain_config: ChainConfig,
    is_l1: bool,
    sim_config: SimTxConfig,
    cancellation: Cancellation,
    /// What is left of the request's gas allowance.
    budget_remaining: u64,
    /// What is left of [`SIMULATION_RESULT_BYTES`].
    result_bytes_left: usize,
    /// The state after the blocks run so far: `overlay` over the base state.
    db: SimulationVmDatabase<StoreVmDatabase>,
    overlay: Arc<SharedSimulationOverlay>,
    /// The EVM kept from one block to the next, whose cache agrees with `db` between them.
    evm: Option<Evm>,
    state_roots: StateRootSource,
    base: BlockHeader,
    base_hash: H256,
    sealed: Vec<SimulatedBlock>,
    /// The blocks after `sealed`, only on inline-Merkle storage.
    unsealed: Vec<UnsealedBlock>,
    /// The accounts `unsealed` changes and the slots it writes.
    unsealed_rows: (usize, usize),
}

impl Simulation<'_> {
    /// Runs `block` on top of the ones before it and makes it part of the simulation.
    fn add_block(&mut self, block: SanitizedBlock) -> Result<(), SimulationError> {
        self.cancellation.check()?;
        let parent = match (self.unsealed.last(), self.sealed.last()) {
            (Some(parent), _) => &parent.block.header,
            (None, Some(parent)) => &parent.block.header,
            (None, None) => &self.base,
        };
        let mut header = make_sim_header(
            parent,
            self.last_known_hash(),
            &block,
            &self.chain_config,
            self.sim_config.validate,
        )?;
        let parent_hash_write = self.can_run_ahead(&header, &block.spec)?;
        if parent_hash_write.is_none() {
            self.seal(&BlockChanges::default())?;
            header.parent_hash = self.last_known_hash();
        }

        let (changes, pre_execution_root) = self.apply_overrides(&block.spec, header.state_root)?;
        // The overrides' merge and root step can take long on a large override set; a
        // request cancelled meanwhile stops before the block's system calls.
        self.cancellation.check()?;

        let run = match parent_hash_write {
            None => self.run_block(header, &block.spec, None)?,
            Some(write) => {
                self.overlay.take_unknown_hash_read();
                let run = self.run_block(header.clone(), &block.spec, Some(write));
                if self.overlay.take_unknown_hash_read() {
                    // Whatever came of it, an error included, came of a wrong hash. The next
                    // blocks likely look for hashes too, so none runs ahead any more.
                    self.cancellation.check()?;
                    self.evm = None;
                    self.strategy.runs_ahead = false;
                    self.stats.reruns += 1;
                    self.seal(&changes)?;
                    header.parent_hash = self.last_known_hash();
                    self.run_block(header, &block.spec, None)?
                } else {
                    let run = run?;
                    self.stats.blocks_ahead += 1;
                    run
                }
            }
        };

        // A block run again was run with its parent's hash.
        let parent_hash_slot = match parent_hash_write {
            Some(ParentHashWrite::Slot(address, slot)) if self.strategy.runs_ahead => {
                Some((address, slot))
            }
            _ => None,
        };
        let withdrawals = block.spec.overrides.withdrawals;
        self.accept(
            run,
            withdrawals,
            parent_hash_slot,
            changes,
            pre_execution_root,
        )
    }

    /// Makes `run` the last block of the simulation, on top of the overrides' `changes` not in
    /// `pre_execution_root`.
    fn accept(
        &mut self,
        run: BlockRun,
        withdrawals: Vec<Withdrawal>,
        parent_hash_slot: Option<(Address, H256)>,
        mut changes: BlockChanges,
        pre_execution_root: H256,
    ) -> Result<(), SimulationError> {
        self.budget_remaining = run.budget_remaining;
        self.result_bytes_left = run.result_bytes_left;
        let mut overlay = self.overlay.write().map_err(internal)?;
        for update in run.updates {
            changes.merge(&mut overlay, update);
        }
        self.cancellation.check()?;

        let mut header = run.header;
        // A block without transactions, such as one filling a gap in the requested
        // numbers, keeps the empty roots and bloom it was built with. A failed call has no
        // logs, so the bloom of every receipt is the bloom of the successful ones.
        if !run.transactions.is_empty() {
            header.transactions_root = compute_transactions_root(&run.transactions, &NativeCrypto);
            (header.receipts_root, header.logs_bloom) =
                compute_receipts_root_and_logs_bloom(&run.receipts, &NativeCrypto);
        }
        let withdrawals = self
            .chain_config
            .is_shanghai_activated(header.timestamp)
            .then_some(withdrawals);
        let mut block = Block::new(
            header,
            BlockBody {
                transactions: run.transactions,
                ommers: Vec::new(),
                withdrawals,
            },
        );
        if matches!(self.state_roots, StateRootSource::Branch(_)) {
            let updates = changes.block_updates(&overlay);
            drop(overlay);
            self.unsealed_rows.0 += updates.len();
            self.unsealed_rows.1 += updates
                .iter()
                .map(|update| update.added_storage.len())
                .sum::<usize>();
            self.unsealed.push(UnsealedBlock {
                block,
                receipts: run.receipts,
                calls: run.calls,
                senders: run.senders,
                updates,
                parent_hash_slot,
            });
            // The next block has to see whether each account has storage.
            if !self.strategy.runs_ahead || !self.knows_which_storage_is_empty(&changes)? {
                self.seal(&BlockChanges::default())?;
            }
        } else {
            block.header.state_root = self.state_roots.apply(
                &self.blockchain.storage,
                &mut overlay,
                &changes,
                pre_execution_root,
            )?;
            self.cancellation.check()?;
            let block_hash = block.header.hash();
            overlay.insert_block_hash(block.header.number, block_hash);
            drop(overlay);
            self.sealed.push(SimulatedBlock {
                block,
                block_hash,
                receipts: run.receipts,
                calls: run.calls,
                senders: run.senders,
            });
        }
        self.sync_evm(&changes)
    }

    /// The hash of the last block that has one.
    fn last_known_hash(&self) -> H256 {
        let last = self.sealed.last();
        last.map_or(self.base_hash, |block| block.block_hash)
    }

    /// Whether the block of `header`, with its `parentHash` still to come, can run before the
    /// ones before it are sealed, and if so what it would do with that hash. It cannot when:
    /// - Only running its EIP-2935 system call tells what it does, or an override changes that
    ///   contract. From Amsterdam on that is always the case, as the block's access list, and so
    ///   its header, holds what the call writes.
    /// - An override may empty an account's storage: telling takes a root step on top of the
    ///   blocks before it.
    /// - What is left of the branch's budget cannot hold the blocks waiting and its overrides.
    fn can_run_ahead(
        &mut self,
        header: &BlockHeader,
        spec: &SimulationBlockSpec,
    ) -> Result<Option<ParentHashWrite>, SimulationError> {
        let overrides = &spec.state_overrides;
        let (accounts, slots) = override_rows(spec);
        if self.unsealed.is_empty()
            || !self.strategy.runs_ahead
            || overrides.contains_key(&HISTORY_STORAGE_ADDRESS.address)
            || overrides.values().any(StateOverride::might_empty_storage)
            || self
                .state_roots
                .ensure_overrides_fit(
                    self.unsealed_rows.0.saturating_add(accounts),
                    self.unsealed_rows.1.saturating_add(slots),
                )
                .is_err()
        {
            return Ok(None);
        }
        let mut evm = self.take_evm(spec)?;
        // A slot of the contract found in the cache would be read without anyone noticing.
        evm.db.forget_account(HISTORY_STORAGE_ADDRESS.address);
        let write = evm.parent_hash_write(header).map_err(internal)?;
        self.evm = Some(evm);
        Ok((write != ParentHashWrite::Opaque).then_some(write))
    }

    /// Applies a block's state overrides, prior to its execution, as part of its changes and
    /// thus of its state root. Returns the changes no root step has taken yet, and the state
    /// root before those, `parent_root` being the root before the block.
    fn apply_overrides(
        &mut self,
        spec: &SimulationBlockSpec,
        parent_root: H256,
    ) -> Result<(BlockChanges, H256), SimulationError> {
        let mut changes = BlockChanges::default();
        let (accounts, slots) = override_rows(spec);
        if accounts == 0 {
            return Ok((changes, parent_root));
        }
        // Overrides whose rows, all taken as new, overflow what is left of the branch's budget
        // fail the request before any of them is copied or its slots collected.
        self.state_roots.ensure_overrides_fit(accounts, slots)?;
        // Every override reads the state from before any of them.
        let mut updates = Vec::with_capacity(accounts);
        for (address, override_) in &spec.state_overrides {
            if override_.has_state_write() {
                self.cancellation.check()?;
                updates.push(state_override_to_update(*address, override_, &self.db)?);
            }
        }
        let mut overlay = self.overlay.write().map_err(internal)?;
        for update in updates {
            changes.merge(&mut overlay, update);
        }
        // The calls read whether each account has storage (`has_storage`, for the
        // EIP-7610 create-collision check). The overlay tells it from the updates alone
        // unless an override may have deleted an account's last slots: those get their
        // roots first, from a root step of their own ahead of the block's.
        let needs_roots = spec
            .state_overrides
            .values()
            .any(StateOverride::might_empty_storage);
        let mut root = parent_root;
        if needs_roots {
            self.cancellation.check()?;
            root = self.state_roots.apply(
                &self.blockchain.storage,
                &mut overlay,
                &changes,
                parent_root,
            )?;
        }
        drop(overlay);
        self.sync_evm(&changes)?;
        if needs_roots {
            changes = BlockChanges::default();
        }
        Ok((changes, root))
    }

    /// The EVM to run a block of `spec` with, taken out of `self` or created.
    fn take_evm(&mut self, spec: &SimulationBlockSpec) -> Result<Evm, SimulationError> {
        let mut evm = match self.evm.take() {
            Some(evm) => evm,
            None => {
                self.stats.evms += 1;
                let mut evm = self.blockchain.new_evm(self.db.clone()).map_err(internal)?;
                if self.strategy.native_system_contracts {
                    evm.enable_native_system_contracts();
                }
                evm
            }
        };
        // The other half of a State Override Set: the account overlay feeds
        // reads, while `movePrecompileToAddress` changes precompile *dispatch*, which
        // is EVM configuration rather than state. Installed per block: each simulated
        // block derives a fresh active-precompile set instead of carrying relocations
        // forward.
        evm.set_precompile_moves(precompile_moves(&spec.state_overrides));
        Ok(evm)
    }

    /// Runs the block of `header` on the state after the blocks before it and its overrides,
    /// changing nothing of the simulation. A block that runs ahead of its parent's hash is given
    /// what it would do with it, and does not do it.
    fn run_block(
        &mut self,
        mut header: BlockHeader,
        spec: &SimulationBlockSpec,
        ahead: Option<ParentHashWrite>,
    ) -> Result<BlockRun, SimulationError> {
        let mut evm = self.take_evm(spec)?;
        let fork = self.chain_config.fork(header.timestamp);
        let is_cancelled = || self.cancellation.is_set();
        // Stops a call inside the interpreter too. Without a flag there is nothing to check,
        // and the interpreter runs exactly as it does without one.
        let cancel_check: Option<&(dyn Fn() -> bool + Sync)> =
            self.cancellation.0.is_some().then_some(&is_cancelled);

        // EIP-7928: an Amsterdam block commits to its Block Access List, so a
        // simulated one has to record it. Enabled *before* the pre-execution system
        // calls, as the payload builder does, so the EIP-4788/2935 writes land in the
        // BAL: index 0 is the pre-execution phase, transaction i takes i + 1, and the
        // post-execution phase takes call_count + 1. Recorded per block: each simulated
        // block builds a fresh BAL.
        let records_bal = self.is_l1 && fork >= Fork::Amsterdam;
        if records_bal {
            evm.enable_bal_recording();
            evm.set_bal_index(0);
        }

        // Pre-execution system calls (EIP-4788 beacon root, EIP-2935 block
        // hash history) run for every simulated block, gap-filled ones
        // included; the history writes are what make BLOCKHASH work.
        if self.is_l1 {
            match ahead {
                None => evm.apply_system_calls(&header),
                Some(_) => evm.apply_system_calls_but_parent_hash(&header),
            }
            .map_err(internal)?;
        }

        let call_count = spec.calls.len();
        let mut transactions = Vec::with_capacity(call_count);
        let mut senders = Vec::with_capacity(call_count);
        let mut receipts = Vec::with_capacity(call_count);
        let mut calls = Vec::with_capacity(call_count);
        let mut gas_tally = BlockGasTally {
            validation: self.sim_config.validate,
            ..Default::default()
        };
        let mut budget_remaining = self.budget_remaining;
        let mut result_bytes_left = self.result_bytes_left;
        let mut blob_gas_used: u64 = 0;
        let mut cumulative_gas_spent: u64 = 0;

        for (call_index, call) in spec.calls.iter().enumerate() {
            self.cancellation.check()?;
            // Set before the transaction is built, so the nonce read below is
            // attributed to this transaction rather than to the previous one.
            if records_bal {
                evm.set_bal_index(u32::try_from(call_index + 1).unwrap_or(u32::MAX));
            }
            let (tx, sender, gas_capped) = build_sim_transaction(
                call,
                &header,
                self.chain_config.chain_id,
                fork,
                &gas_tally,
                budget_remaining,
                &mut evm,
            )?;
            let mut report = match evm.execute_tx_simulate_with_cancel(
                &tx,
                &header,
                &mut cumulative_gas_spent,
                sender,
                &self.sim_config,
                cancel_check,
            ) {
                Ok(result) => result,
                // Validation failures abort the whole request; reverts and
                // halts below are per-call results with the tx included.
                Err(SimulationTxError::Validation(validation_error)) => {
                    return Err(SimulationError::InvalidTx(validation_error));
                }
                // A call stopped by the cancellation comes back as an EVM error.
                Err(SimulationTxError::Evm(_)) if is_cancelled() => return Err(timed_out()),
                Err(SimulationTxError::Evm(evm_error)) => return Err(internal(evm_error)),
            };

            result_bytes_left = result_bytes_left
                .checked_sub(result_bytes(&report))
                .ok_or_else(|| {
                    SimulationError::ClientLimit(format!(
                        "call results exceed {SIMULATION_RESULT_BYTES} bytes"
                    ))
                })?;
            gas_tally.add(report.gas_used, report.state_gas_used);
            budget_remaining = budget_remaining.saturating_sub(report.gas_used);
            blob_gas_used += (tx.blob_versioned_hashes().len() * GAS_PER_BLOB as usize) as u64;

            // Trace-transfer logs go to the per-call results but must stay
            // out of receipts, the logs bloom and request extraction.
            let receipt_logs: Vec<Log> = if self.sim_config.trace_transfers {
                report
                    .logs
                    .iter()
                    .filter(|log| log.address != TRACE_TRANSFER_ADDRESS)
                    .cloned()
                    .collect()
            } else if report.is_success() {
                report.logs.clone()
            } else {
                std::mem::take(&mut report.logs)
            };
            let receipt = Receipt::new(
                tx.tx_type(),
                report.is_success(),
                cumulative_gas_spent,
                receipt_logs,
            );

            // Pre-EIP-7778 `gas_used` is already post-refund, so the
            // pre-refund figure is reconstructed from the refund counter.
            let max_used_gas = if fork >= Fork::Amsterdam {
                report.gas_used
            } else {
                report.gas_spent + report.gas_refunded
            };
            let call_result = match report.result {
                TxResult::Success => SimulatedCallResult {
                    success: true,
                    return_data: report.output,
                    gas_used: report.gas_spent,
                    max_used_gas,
                    logs: report.logs,
                    error: None,
                },
                TxResult::Revert(vm_error) => {
                    let error = if vm_error.is_revert_opcode() {
                        SimulatedCallError::Revert {
                            output: report.output,
                        }
                    } else {
                        let mut reason = vm_error.to_string();
                        if gas_capped {
                            reason += " (gas limit was capped by the RPC server's global gas cap)";
                        }
                        SimulatedCallError::Halt { reason }
                    };
                    SimulatedCallResult {
                        success: false,
                        return_data: Bytes::new(),
                        gas_used: report.gas_spent,
                        max_used_gas,
                        logs: Vec::new(),
                        error: Some(error),
                    }
                }
            };

            transactions.push(tx);
            senders.push(sender);
            receipts.push(receipt);
            calls.push(call_result);
        }

        header.gas_used = gas_tally.block_gas_used(fork);
        if header.blob_gas_used.is_some() {
            header.blob_gas_used = Some(blob_gas_used);
        }

        // Post-execution phase (withdrawals, EIP-7685 request system calls).
        if records_bal {
            evm.set_bal_index(u32::try_from(call_count + 1).unwrap_or(u32::MAX));
        }

        if !spec.overrides.withdrawals.is_empty() {
            evm.process_withdrawals(&spec.overrides.withdrawals)
                .map_err(internal)?;
        }

        // EIP-7685 request system calls (withdrawal/consolidation queues).
        if self.is_l1 && self.chain_config.is_prague_activated(header.timestamp) {
            let requests = evm.extract_requests(&receipts, &header).map_err(internal)?;
            let encoded: Vec<_> = requests.iter().map(|request| request.encode()).collect();
            header.requests_hash = Some(compute_requests_hash(&encoded));
        }

        // Taken once every phase has been recorded; `None` before Amsterdam, which
        // leaves the header field unset as a pre-fork block requires.
        header.block_access_list_hash = evm.take_bal().map(|bal| bal.compute_hash(&NativeCrypto));

        let updates = if self.strategy.keeps_evm {
            let updates = evm.flush_state_transitions().map_err(internal)?;
            self.evm = Some(evm);
            updates
        } else {
            evm.get_state_transitions().map_err(internal)?
        };
        Ok(BlockRun {
            header,
            transactions,
            senders,
            receipts,
            calls,
            updates,
            budget_remaining,
            result_bytes_left,
        })
    }

    /// Whether the overlay tells, without a root step, which of the accounts whose storage
    /// `changes` wrote are left without any.
    fn knows_which_storage_is_empty(
        &self,
        changes: &BlockChanges,
    ) -> Result<bool, SimulationError> {
        for (address, touched) in &changes.0 {
            if !touched.written.is_empty()
                && !self
                    .db
                    .knows_whether_storage_is_empty(*address)
                    .map_err(internal)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Brings the cache of the EVM kept between blocks in line with the state after `changes`,
    /// which the overlay holds and the EVM no longer has pending, as if it had been created on
    /// that state.
    fn sync_evm(&mut self, changes: &BlockChanges) -> Result<(), SimulationError> {
        let Some(evm) = &mut self.evm else {
            return Ok(());
        };
        for (address, touched) in &changes.0 {
            if touched.cleared {
                evm.db.forget_account(*address);
                continue;
            }
            let state = self.db.get_account_state(*address).map_err(internal)?;
            let overlay = self.overlay.read().map_err(internal)?;
            let slots = overlay.get_update(address).into_iter().flat_map(|update| {
                let written = touched.written.iter();
                written.filter_map(|key| Some((*key, *update.added_storage.get(key)?)))
            });
            evm.db
                .sync_account(*address, state.unwrap_or_default(), slots);
        }
        Ok(())
    }

    /// Computes the state roots of the unsealed blocks, and with them their hashes, each the
    /// `parentHash` of the next. `later` are the changes the overlay already has from after
    /// those blocks.
    fn seal(&mut self, later: &BlockChanges) -> Result<(), SimulationError> {
        let parent_hash = self.last_known_hash();
        let StateRootSource::Branch(branch) = &mut self.state_roots else {
            // Blocks get their roots as they run.
            return Ok(());
        };
        if self.unsealed.is_empty() {
            return Ok(());
        }
        self.cancellation.check()?;
        self.unsealed_rows = (0, 0);
        let mut blocks = std::mem::take(&mut self.unsealed);
        let chain = blocks
            .iter_mut()
            .map(|block| PreviewChainBlock {
                updates: std::mem::take(&mut block.updates),
                parent_hash_slot: block.parent_hash_slot,
            })
            .collect();
        let mut hashes = Vec::with_capacity(blocks.len());
        let cancellation = &self.cancellation;
        let roots = branch.apply_block_chain(parent_hash, chain, &mut |index, state_root| {
            if cancellation.is_set() {
                return Err(StoreError::Custom("simulation cancelled".to_string()));
            }
            let block = blocks.get_mut(index).ok_or_else(|| {
                StoreError::Custom(format!("no simulated block {index} to compute a root of"))
            })?;
            let header = &mut block.block.header;
            header.parent_hash = hashes.last().copied().unwrap_or(parent_hash);
            header.state_root = state_root;
            hashes.push(header.hash());
            Ok(header.hash())
        });
        self.cancellation.check()?;
        let roots = roots.map_err(store_error)?;
        if roots.len() != blocks.len() || hashes.len() != blocks.len() {
            return Err(internal("a simulated block was left without a state root"));
        }

        let mut overlay = self.overlay.write().map_err(internal)?;
        for ((block, block_hash), (_, storage_roots)) in blocks.into_iter().zip(hashes).zip(roots) {
            if let Some((address, slot)) = block.parent_hash_slot {
                let parent_hash = block.block.header.parent_hash;
                let mut update = AccountUpdate::new(address);
                update
                    .added_storage
                    .insert(slot, U256::from_big_endian(parent_hash.as_bytes()));
                overlay.merge_update(update);
                if let Some(evm) = &mut self.evm {
                    evm.db.forget_account(address);
                }
            }
            for (address, storage_root) in storage_roots {
                // Storage changed since has another root by now.
                if !later.changes_storage(&address) {
                    overlay.record_storage_root(address, storage_root);
                }
            }
            overlay.insert_block_hash(block.block.header.number, block_hash);
            self.sealed.push(SimulatedBlock {
                block: block.block,
                block_hash,
                receipts: block.receipts,
                calls: block.calls,
                senders: block.senders,
            });
        }
        Ok(())
    }
}

/// The accounts the state overrides of `spec` write and the storage slots they set.
fn override_rows(spec: &SimulationBlockSpec) -> (usize, usize) {
    let writes = spec
        .state_overrides
        .values()
        .filter(|override_| override_.has_state_write());
    writes.fold((0, 0), |(accounts, slots), override_| {
        let written = match &override_.storage_mode {
            StorageMode::None => 0,
            StorageMode::Replace(map) | StorageMode::Diff(map) => map.len(),
        };
        (accounts + 1, slots.saturating_add(written))
    })
}

impl Blockchain {
    /// Execute an `eth_simulateV1` request: simulate a chain of blocks on top
    /// of `request.base`, chaining state across blocks, without committing
    /// anything to the store.
    pub fn simulate_v1(
        &self,
        request: SimulationRequest,
    ) -> Result<Vec<SimulatedBlock>, SimulationError> {
        self.simulate_v1_with(
            request,
            Strategy::of(&self.options.r#type),
            SIMULATION_OVERLAY_BYTES,
        )
        .map(|(blocks, _)| blocks)
    }

    /// [`Self::simulate_v1`] run as `strategy` says, with at most `overlay_bytes` to compute its
    /// state roots (see [`SIMULATION_OVERLAY_BYTES`]).
    fn simulate_v1_with(
        &self,
        request: SimulationRequest,
        strategy: Strategy,
        overlay_bytes: usize,
    ) -> Result<(Vec<SimulatedBlock>, RunStats), SimulationError> {
        let base = request.base;
        let base_hash = base.hash();
        let blocks = sanitize_blocks(&base, request.blocks)?;
        let cancellation = Cancellation(request.cancelled);
        cancellation.check()?;

        let store_db = StoreVmDatabase::new_with_state_view(self.storage.clone(), base.clone())
            .map_err(internal)?;
        // Format v2/v6 inline-Merkle storage (`EthrexDB`) stores no tries: a private branch of
        // the base block takes each root step's changes instead. One step per block, and one
        // more ahead of each block with an override that may empty an account's storage.
        let state_roots = if self.storage.is_inline_merkle_v2() {
            let max_depth = blocks.len()
                + blocks
                    .iter()
                    .filter(|block| {
                        block
                            .spec
                            .state_overrides
                            .values()
                            .any(StateOverride::might_empty_storage)
                    })
                    .count();
            match self
                .storage
                .begin_flat_v2_preview_branch(
                    base.number,
                    base_hash,
                    base.state_root,
                    max_depth.max(1),
                    overlay_bytes,
                )
                .map_err(store_error)?
            {
                Some(branch) => StateRootSource::Branch(branch),
                None => StateRootSource::Unavailable,
            }
        } else {
            match store_db.state_view() {
                Some(view) => {
                    StateRootSource::Tries(SimulatedStateRoots::over(view.clone(), overlay_bytes)?)
                }
                None => {
                    match SimulatedStateRoots::open(&self.storage, base.state_root, overlay_bytes)?
                    {
                        Some(tries) => StateRootSource::Tries(tries),
                        None => StateRootSource::Cumulative {
                            base_hash,
                            max_bytes: overlay_bytes,
                        },
                    }
                }
            }
        };
        // Changed between blocks under the databases and EVMs that read through it.
        let overlay: Arc<SharedSimulationOverlay> =
            Arc::new(SimulationOverlay::new(base.number).into());
        let mut simulation = Simulation {
            blockchain: self,
            strategy,
            stats: RunStats::default(),
            chain_config: self.storage.get_chain_config(),
            is_l1: matches!(self.options.r#type, BlockchainType::L1),
            sim_config: SimTxConfig {
                validate: request.validation,
                trace_transfers: request.trace_transfers,
            },
            cancellation,
            budget_remaining: if request.gas_cap == 0 {
                u64::MAX
            } else {
                request.gas_cap
            },
            result_bytes_left: SIMULATION_RESULT_BYTES,
            db: SimulationVmDatabase::new(store_db, overlay.clone()),
            overlay,
            evm: None,
            state_roots,
            base,
            base_hash,
            sealed: Vec::with_capacity(blocks.len()),
            unsealed: Vec::new(),
            unsealed_rows: (0, 0),
        };
        for block in blocks {
            if let Err(error) = simulation.add_block(block) {
                // Block by block, the roots of the blocks before this one came first, and
                // if they cannot be computed that is the request's error.
                if !simulation.cancellation.is_set() {
                    simulation.seal(&BlockChanges::default())?;
                }
                return Err(error);
            }
        }
        simulation.seal(&BlockChanges::default())?;
        Ok((simulation.sealed, simulation.stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_header(number: u64, timestamp: u64) -> BlockHeader {
        BlockHeader {
            number,
            timestamp,
            gas_limit: 30_000_000,
            ..Default::default()
        }
    }

    fn spec_with(number: Option<u64>, time: Option<u64>) -> SimulationBlockSpec {
        SimulationBlockSpec {
            overrides: SimBlockOverrides {
                number,
                time,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn an_l2_runs_block_by_block() {
        assert_eq!(Strategy::of(&BlockchainType::L1), Strategy::FASTEST);
        assert_eq!(
            Strategy::of(&BlockchainType::L2(Default::default())),
            Strategy::BLOCK_BY_BLOCK
        );
    }

    #[test]
    fn sanitize_defaults_number_and_timestamp() {
        let base = base_header(100, 1000);
        let blocks =
            sanitize_blocks(&base, vec![spec_with(None, None), spec_with(None, None)]).unwrap();
        assert_eq!(
            blocks
                .iter()
                .map(|b| (b.number, b.timestamp))
                .collect::<Vec<_>>(),
            vec![(101, 1012), (102, 1024)]
        );
    }

    #[test]
    fn sanitize_fills_gaps_with_empty_blocks() {
        let base = base_header(100, 1000);
        let blocks = sanitize_blocks(&base, vec![spec_with(Some(104), None)]).unwrap();
        assert_eq!(
            blocks
                .iter()
                .map(|b| (b.number, b.timestamp))
                .collect::<Vec<_>>(),
            vec![(101, 1012), (102, 1024), (103, 1036), (104, 1048)]
        );
        assert!(blocks[0].spec.calls.is_empty());
    }

    #[test]
    fn sanitize_rejects_non_ascending_numbers() {
        let base = base_header(100, 1000);
        let err = sanitize_blocks(
            &base,
            vec![spec_with(Some(110), None), spec_with(Some(105), None)],
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                SimulationError::BlockNumberNotAscending {
                    given: 105,
                    prev: 110
                }
            ),
            "unexpected error: {err:?}"
        );
        // Equal numbers are rejected too (this is how "more blocks than fit
        // between two explicit numbers" surfaces).
        let err = sanitize_blocks(
            &base,
            vec![
                spec_with(Some(101), None),
                spec_with(None, None),
                spec_with(Some(102), None),
            ],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            SimulationError::BlockNumberNotAscending {
                given: 102,
                prev: 102
            }
        ));
    }

    #[test]
    fn sanitize_rejects_non_increasing_timestamps() {
        let base = base_header(100, 1000);
        let err = sanitize_blocks(
            &base,
            vec![spec_with(None, Some(1100)), spec_with(None, Some(1100))],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            SimulationError::TimestampNotAscending {
                given: 1100,
                prev: 1100
            }
        ));
    }

    #[test]
    fn sanitize_rejects_more_than_256_blocks_above_base() {
        let base = base_header(100, 1000);
        let err = sanitize_blocks(&base, vec![spec_with(Some(100 + 257), None)]).unwrap_err();
        assert!(matches!(err, SimulationError::TooManyBlocks));
        // Exactly 256 above the base is allowed.
        assert!(sanitize_blocks(&base, vec![spec_with(Some(100 + 256), None)]).is_ok());
    }

    #[test]
    fn sanitize_rejects_a_difficulty_override() {
        let base = base_header(100, 1000);
        let mut spec = spec_with(None, None);
        spec.overrides.difficulty = Some(U256::one());
        let err = sanitize_blocks(&base, vec![spec]).unwrap_err();
        assert!(matches!(
            err,
            SimulationError::InvalidParams(ref message)
                if message == "block 101: difficulty override is not allowed after the merge"
        ));
    }

    #[test]
    fn sanitize_timestamp_continues_across_gap_blocks() {
        let base = base_header(100, 1000);
        // Gap blocks advance the timestamp; the explicit block must beat them.
        let err = sanitize_blocks(&base, vec![spec_with(Some(103), Some(1020))]).unwrap_err();
        assert!(matches!(
            err,
            SimulationError::TimestampNotAscending {
                given: 1020,
                prev: 1024
            }
        ));
    }

    #[test]
    fn header_defaults_inherit_and_zero_base_fee_without_validation() {
        let chain_config = ChainConfig::default();
        let mut parent = base_header(100, 1000);
        parent.coinbase = Address::repeat_byte(0xab);
        parent.base_fee_per_gas = Some(1_000_000_000);
        let sanitized = SanitizedBlock {
            spec: SimulationBlockSpec::default(),
            number: 101,
            timestamp: 1012,
        };
        let header =
            make_sim_header(&parent, parent.hash(), &sanitized, &chain_config, false).unwrap();
        assert_eq!(header.coinbase, parent.coinbase);
        assert_eq!(header.gas_limit, parent.gas_limit);
        assert_eq!(header.base_fee_per_gas, Some(0));
        assert_eq!(header.number, 101);
        assert_eq!(header.timestamp, 1012);
        assert_eq!(header.parent_hash, parent.hash());

        let validated =
            make_sim_header(&parent, parent.hash(), &sanitized, &chain_config, true).unwrap();
        // Parent used exactly its gas target (0 used of 30M) so the base fee
        // decreases; what matters here is that it is EIP-1559-derived, not 0.
        assert!(validated.base_fee_per_gas.unwrap() > 0);
    }

    #[test]
    fn header_respects_overrides() {
        let chain_config = ChainConfig::default();
        let parent = base_header(100, 1000);
        let sanitized = SanitizedBlock {
            spec: SimulationBlockSpec {
                overrides: SimBlockOverrides {
                    gas_limit: Some(10_000_000),
                    coinbase: Some(Address::repeat_byte(0x01)),
                    base_fee_per_gas: Some(7),
                    difficulty: Some(U256::from(5)),
                    ..Default::default()
                },
                ..Default::default()
            },
            number: 101,
            timestamp: 1012,
        };
        let header =
            make_sim_header(&parent, parent.hash(), &sanitized, &chain_config, false).unwrap();
        assert_eq!(header.gas_limit, 10_000_000);
        assert_eq!(header.coinbase, Address::repeat_byte(0x01));
        assert_eq!(header.base_fee_per_gas, Some(7));
        assert_eq!(header.difficulty, U256::from(5));
    }

    #[test]
    fn amsterdam_execution_reservation_depends_on_validation() {
        let gas_limit = 25_000_000;
        let strict = BlockGasTally {
            total: 1_000_000,
            regular: 1_000_000,
            state: 0,
            validation: true,
        };
        let relaxed = BlockGasTally {
            validation: false,
            ..strict
        };
        assert!(strict.allows(gas_limit, gas_limit, Fork::Amsterdam));
        assert!(!relaxed.allows(gas_limit, gas_limit, Fork::Amsterdam));
    }

    #[test]
    fn amsterdam_inferred_gas_uses_the_strict_reservation_cap() {
        let gas_limit = 25_000_000;
        let strict = BlockGasTally {
            total: 1_000_000,
            regular: 1_000_000,
            state: 0,
            validation: true,
        };
        let relaxed = BlockGasTally {
            validation: false,
            ..strict
        };
        assert_eq!(strict.remaining(gas_limit, Fork::Amsterdam), gas_limit);
        assert_eq!(
            relaxed.remaining(gas_limit, Fork::Amsterdam),
            gas_limit - 1_000_000
        );
    }
}

#[cfg(test)]
mod state_root_tests {
    use super::*;
    use ethrex_common::types::{Genesis, GenesisAccount};
    use ethrex_storage::EngineType;

    fn address(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    /// A store at its genesis: `a` holds slots 1 and 2, `b` no storage, `c` slot 3.
    async fn store_at_genesis() -> (Store, BlockHeader) {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(root_test_genesis()).await.unwrap();
        let header = store.get_block_header(0).unwrap().unwrap();
        (store, header)
    }

    fn root_test_genesis() -> Genesis {
        let account = |balance: u64, storage: &[(u64, u64)]| GenesisAccount {
            code: Bytes::new(),
            storage: storage
                .iter()
                .map(|(key, value)| (U256::from(*key), U256::from(*value)))
                .collect(),
            balance: U256::from(balance),
            nonce: 0,
        };
        let mut genesis = Genesis::default();
        genesis
            .alloc
            .insert(address(0xa), account(1, &[(1, 5), (2, 6)]));
        genesis.alloc.insert(address(0xb), account(2, &[]));
        genesis.alloc.insert(address(0xc), account(3, &[(3, 7)]));
        genesis
    }

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo {
            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            balance: U256::from(balance),
            nonce,
        }
    }

    fn update(
        at: u8,
        info: Option<AccountInfo>,
        storage: &[(u64, u64)],
        removed_storage: bool,
    ) -> AccountUpdate {
        let mut update = AccountUpdate::new(address(at));
        update.info = info;
        update.removed_storage = removed_storage;
        update.added_storage = storage
            .iter()
            .map(|(key, value)| (slot(*key), U256::from(*value)))
            .collect();
        update
    }

    fn removed(at: u8) -> AccountUpdate {
        AccountUpdate::removed(address(at))
    }

    /// A destruction as LEVM emits it for a pre-Cancun `SELFDESTRUCT` or an account left
    /// empty: `removed`, along with the emptied account's info and code.
    fn destroyed(at: u8) -> AccountUpdate {
        AccountUpdate {
            info: Some(AccountInfo::default()),
            code: Some(ethrex_common::types::Code::default()),
            ..removed(at)
        }
    }

    /// The roots and bloom set directly for a block without transactions SHALL be the ones
    /// built from its empty lists.
    #[test]
    fn empty_block_roots_match_the_built_ones() {
        assert_eq!(
            compute_transactions_root(&[], &NativeCrypto),
            *EMPTY_TRIE_HASH
        );
        assert_eq!(
            compute_receipts_root_and_logs_bloom(&[], &NativeCrypto),
            (*EMPTY_TRIE_HASH, ethrex_common::Bloom::default())
        );
        assert_eq!(
            compute_withdrawals_root(&[], &NativeCrypto),
            *EMPTY_TRIE_HASH
        );
    }

    /// Each simulated block's root, from the tries changed block by block, SHALL equal the
    /// root the commit path gives applying every update of every block so far, in order, to
    /// the base state, through the changes [`root_test_blocks`] lists.
    #[tokio::test]
    async fn incremental_roots_match_the_cumulative_application() {
        let (store, genesis) = store_at_genesis().await;
        let blocks = root_test_blocks();
        let mut roots =
            SimulatedStateRoots::open(&store, genesis.state_root, SIMULATION_OVERLAY_BYTES)
                .unwrap()
                .unwrap();
        let mut overlay = SimulationOverlay::new(genesis.number);
        let mut applied = Vec::new();
        let mut parent_root = genesis.state_root;
        for (number, block) in blocks.into_iter().enumerate() {
            applied.extend(block.iter().cloned());
            let mut changes = BlockChanges::default();
            for update in block {
                changes.merge(&mut overlay, update);
            }
            let root = roots.apply(&mut overlay, &changes, parent_root).unwrap();
            let expected = store
                .apply_account_updates_batch(genesis.hash(), &applied)
                .unwrap()
                .unwrap()
                .state_trie_hash;
            assert_eq!(root, expected, "block {number}");
            parent_root = root;
        }
        assert_ne!(parent_root, genesis.state_root);
    }

    /// One update list per simulated block, through account creation, balance, nonce and
    /// storage changes, slots set to zero, storage reset by a replacing override, destruction
    /// (bare, and as LEVM emits it, carrying the emptied account's info and code, which the
    /// commit path ignores), re-creation over a destroyed account (in a later block and in a
    /// later update of the same block), storage-only changes to absent and destroyed accounts,
    /// and blocks that change nothing.
    fn root_test_blocks() -> Vec<Vec<AccountUpdate>> {
        vec![
            vec![
                update(0xa, Some(info(10, 1)), &[(1, 9), (2, 0)], false),
                update(0xd, Some(info(0, 1)), &[(4, 1)], false),
                update(0xb, None, &[(5, 3)], false),
            ],
            vec![],
            vec![
                removed(0xc),
                update(0xa, Some(info(11, 1)), &[(7, 8)], true),
                update(0xd, None, &[(4, 0)], false),
            ],
            vec![
                update(0xc, Some(info(5, 0)), &[(3, 1)], false),
                update(0xa, None, &[(7, 9), (8, 1)], false),
                update(0xe, None, &[(9, 2)], false),
            ],
            vec![
                destroyed(0xc),
                removed(0xa),
                update(0xa, Some(info(12, 0)), &[(1, 4)], false),
            ],
            vec![
                update(0xb, Some(info(2, 0)), &[], true),
                removed(0xf),
                update(0xc, None, &[(3, 0), (10, 10)], false),
            ],
            vec![
                update(0xf, None, &[(11, 1)], false),
                update(0xd, Some(info(1, 2)), &[], false),
                destroyed(0xe),
            ],
            vec![],
        ]
    }

    /// Applies blocks that each write `slots` new slots of one account to `source` until it
    /// refuses one, which it has to do for lack of room before `most_slots` are written, and
    /// returns the slots written by then.
    fn slots_until_refused(
        store: &Store,
        mut source: StateRootSource,
        base_root: H256,
        slots: u64,
        most_slots: usize,
    ) -> usize {
        let mut overlay = SimulationOverlay::new(0);
        let mut root = base_root;
        for block in 0..=most_slots as u64 / slots {
            let mut changes = BlockChanges::default();
            let written: Vec<_> = (0..slots).map(|slot| (block * slots + slot, 1)).collect();
            changes.merge(&mut overlay, update(0xc, None, &written, false));
            match source.apply(store, &mut overlay, &changes, root) {
                Ok(next) => root = next,
                Err(SimulationError::ClientLimit(message)) => {
                    assert!(message.contains("overlay"), "{message}");
                    return (block * slots) as usize;
                }
                Err(other) => panic!("{other:?}"),
            }
        }
        panic!("never refused");
    }

    /// A simulation's tries SHALL be held to their budget by the memory their nodes take, which
    /// is several times what the slots written take at the least, and so SHALL state overrides
    /// before any is applied. Where there are no tries to measure, the changes themselves SHALL be
    /// held to it.
    #[tokio::test]
    async fn tries_and_cumulative_changes_are_held_to_the_overlay_budget() {
        const BUDGET: usize = 1024 * 1024;
        let (store, genesis) = store_at_genesis().await;
        let tries = || {
            StateRootSource::Tries(
                SimulatedStateRoots::open(&store, genesis.state_root, BUDGET)
                    .unwrap()
                    .unwrap(),
            )
        };
        let cumulative = || StateRootSource::Cumulative {
            base_hash: genesis.hash(),
            max_bytes: BUDGET,
        };
        let most_slots = BUDGET / MIN_TRIE_SLOT_BYTES;
        for source in [tries(), cumulative()] {
            assert!(source.ensure_overrides_fit(1, most_slots - 1).is_ok());
            assert!(matches!(
                source.ensure_overrides_fit(1, most_slots),
                Err(SimulationError::ClientLimit(_))
            ));
        }

        let in_tries = slots_until_refused(&store, tries(), genesis.state_root, 100, most_slots);
        assert!(
            (500..most_slots / 2).contains(&in_tries),
            "{in_tries} of {most_slots}"
        );
        // One step is refused too, before it is applied when its rows alone are too many.
        for slots in [most_slots as u64 / 2, most_slots as u64 + 1] {
            let in_one = slots_until_refused(&store, tries(), genesis.state_root, slots, 0);
            assert_eq!(in_one, 0, "{slots}");
        }
        let in_changes =
            slots_until_refused(&store, cumulative(), genesis.state_root, 1_000, most_slots);
        assert_eq!(in_changes, most_slots / 1_000 * 1_000);
    }

    /// On inline-Merkle storage, each block's root from a branch that takes only that block's
    /// changes SHALL equal the root the commit path previews applying every update of every
    /// block so far, in order, to the base state, and the root the base state's tries give in
    /// memory; both SHALL record the same storage root for every account a block changes; a
    /// storage reset SHALL be applied in the block that made it and in no later one, so slots
    /// written after it in later blocks stay; and nothing SHALL reach the canonical state.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn branch_roots_match_the_one_shot_preview_of_the_cumulative_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        store.add_initial_state(root_test_genesis()).await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let (tries_store, tries_genesis) = store_at_genesis().await;
        assert_eq!(genesis.state_root, tries_genesis.state_root);

        let mut blocks = root_test_blocks();
        blocks.extend([
            vec![update(0xc, Some(info(7, 0)), &[(20, 1)], true)],
            vec![update(0xc, None, &[(21, 2)], false)],
            vec![update(0xc, None, &[(22, 3), (20, 0)], false)],
            vec![update(0xc, None, &[(21, 5)], false)],
        ]);
        let mut branch = StateRootSource::Branch(
            store
                .begin_flat_v2_preview_branch(
                    genesis.number,
                    genesis.hash(),
                    genesis.state_root,
                    blocks.len(),
                    SIMULATION_OVERLAY_BYTES,
                )
                .unwrap()
                .unwrap(),
        );
        let mut tries = StateRootSource::Tries(
            SimulatedStateRoots::open(&tries_store, genesis.state_root, SIMULATION_OVERLAY_BYTES)
                .unwrap()
                .unwrap(),
        );
        let mut branch_overlay = SimulationOverlay::new(genesis.number);
        let mut tries_overlay = SimulationOverlay::new(genesis.number);
        let mut applied = Vec::new();
        let mut parent_root = genesis.state_root;
        for (number, block) in blocks.into_iter().enumerate() {
            applied.extend(block.iter().cloned());
            let mut branch_changes = BlockChanges::default();
            let mut tries_changes = BlockChanges::default();
            for update in block {
                branch_changes.merge(&mut branch_overlay, update.clone());
                tries_changes.merge(&mut tries_overlay, update);
            }
            let touched: Vec<Address> = branch_changes.0.keys().copied().collect();
            let root = branch
                .apply(&store, &mut branch_overlay, &branch_changes, parent_root)
                .unwrap();
            let one_shot = store
                .preview_account_updates_state_root(genesis.hash(), &applied)
                .unwrap()
                .unwrap();
            assert_eq!(root, one_shot, "block {number}");
            assert_eq!(
                root,
                tries
                    .apply(
                        &tries_store,
                        &mut tries_overlay,
                        &tries_changes,
                        parent_root
                    )
                    .unwrap(),
                "block {number}"
            );
            for address in touched {
                assert_eq!(
                    branch_overlay.storage_root(&address),
                    tries_overlay.storage_root(&address),
                    "block {number}, account {address:?}"
                );
            }
            parent_root = root;
        }
        assert_ne!(parent_root, genesis.state_root);
        assert_eq!(
            store.inline_merkle_v2_head_root(),
            Some(genesis.state_root),
            "the branch must never move the canonical head"
        );
    }

    /// The state root after `steps`, each a root step of its own on top of the one before, on
    /// `store` at its genesis, and the storage root recorded for `account` by then.
    fn roots_after(
        store: &Store,
        genesis: &BlockHeader,
        steps: Vec<Vec<AccountUpdate>>,
        account: Address,
    ) -> (H256, Option<H256>) {
        let mut source = if store.is_inline_merkle_v2() {
            StateRootSource::Branch(
                store
                    .begin_flat_v2_preview_branch(
                        genesis.number,
                        genesis.hash(),
                        genesis.state_root,
                        steps.len(),
                        SIMULATION_OVERLAY_BYTES,
                    )
                    .unwrap()
                    .unwrap(),
            )
        } else {
            StateRootSource::Tries(
                SimulatedStateRoots::open(store, genesis.state_root, SIMULATION_OVERLAY_BYTES)
                    .unwrap()
                    .unwrap(),
            )
        };
        let mut overlay = SimulationOverlay::new(genesis.number);
        let mut root = genesis.state_root;
        for step in steps {
            let mut changes = BlockChanges::default();
            for update in step {
                changes.merge(&mut overlay, update);
            }
            root = source.apply(store, &mut overlay, &changes, root).unwrap();
        }
        (root, overlay.storage_root(&account))
    }

    /// The changes of a state override and those of the calls after it SHALL give, applied in
    /// one root step, the state root and the storage root they give in a step each, and the
    /// state root the commit path gives them in order; and the storage root SHALL be the empty
    /// one exactly when no slot is left, whatever the override and the calls wrote to it.
    #[tokio::test]
    async fn override_and_call_changes_give_the_same_roots_in_one_step_as_in_two() {
        #[cfg_attr(not(feature = "ethrexdb"), allow(unused_mut))]
        let mut stores = vec![store_at_genesis().await];
        #[cfg(feature = "ethrexdb")]
        let dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "ethrexdb")]
        {
            let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
            store.add_initial_state(root_test_genesis()).await.unwrap();
            assert!(store.is_inline_merkle_v2());
            let genesis = store.get_block_header(0).unwrap().unwrap();
            stores.push((store, genesis));
        }
        // `a` holds slots 1 and 2 in the base state; `d` does not exist there.
        let cases = [
            (
                "a replaced slot zeroed by a call",
                update(0xa, Some(info(1, 0)), &[(4, 1)], true),
                update(0xa, None, &[(4, 0)], false),
                true,
            ),
            (
                "a replaced slot of an absent account zeroed by a call",
                update(0xd, Some(info(0, 0)), &[(4, 1)], true),
                update(0xd, None, &[(4, 0)], false),
                true,
            ),
            (
                "one of two replaced slots zeroed by a call",
                update(0xa, Some(info(1, 0)), &[(4, 1), (5, 1)], true),
                update(0xa, None, &[(4, 0)], false),
                false,
            ),
            (
                "a replacement with zero slots only",
                update(0xa, Some(info(1, 0)), &[(1, 0), (4, 0)], true),
                update(0xa, Some(info(3, 1)), &[], false),
                true,
            ),
            (
                "emptied storage written by a call",
                update(0xa, Some(info(1, 0)), &[], true),
                update(0xa, None, &[(1, 3)], false),
                false,
            ),
            (
                "an added slot zeroed by a call",
                update(0xa, Some(info(1, 0)), &[(7, 1)], false),
                update(0xa, None, &[(7, 0)], false),
                false,
            ),
            (
                "every slot zeroed by the override and the call together",
                update(0xa, Some(info(1, 0)), &[(1, 0), (7, 1)], false),
                update(0xa, None, &[(2, 0), (7, 0)], false),
                true,
            ),
            (
                "every slot zeroed by the override and one written by a call",
                update(0xa, Some(info(1, 0)), &[(1, 0), (2, 0)], false),
                update(0xa, None, &[(1, 3)], false),
                false,
            ),
            (
                "a replaced account destroyed by a call",
                update(0xa, Some(info(1, 0)), &[(4, 1)], true),
                destroyed(0xa),
                true,
            ),
        ];
        for (store, genesis) in &stores {
            for (name, override_, call, empties) in &cases {
                let (override_, call) = (override_.clone(), call.clone());
                let account = override_.address;
                let in_two = vec![vec![override_.clone()], vec![call.clone()]];
                let in_one = vec![vec![override_.clone(), call.clone()]];
                let (root, storage_root) = roots_after(store, genesis, in_one, account);
                assert_eq!(
                    (root, storage_root),
                    roots_after(store, genesis, in_two, account),
                    "{name}"
                );
                assert_eq!(
                    root,
                    store
                        .preview_account_updates_state_root(genesis.hash(), &[override_, call])
                        .unwrap()
                        .unwrap(),
                    "{name}"
                );
                assert_eq!(storage_root == Some(*EMPTY_TRIE_HASH), *empties, "{name}");
            }
        }
    }

    /// A block that changes nothing SHALL keep its parent's root without touching the
    /// tries, and a block that undoes every change SHALL give back the base root.
    #[tokio::test]
    async fn unchanged_and_reverted_blocks_keep_their_roots() {
        let (store, genesis) = store_at_genesis().await;
        let mut roots =
            SimulatedStateRoots::open(&store, genesis.state_root, SIMULATION_OVERLAY_BYTES)
                .unwrap()
                .unwrap();
        let mut overlay = SimulationOverlay::new(genesis.number);
        let sentinel = H256::repeat_byte(0x77);
        assert_eq!(
            roots
                .apply(&mut overlay, &BlockChanges::default(), sentinel)
                .unwrap(),
            sentinel
        );
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(99, 9)), &[(1, 0)], false),
        );
        let changed = roots
            .apply(&mut overlay, &changes, genesis.state_root)
            .unwrap();
        assert_ne!(changed, genesis.state_root);
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(1, 0)), &[(1, 5)], false),
        );
        assert_eq!(
            roots.apply(&mut overlay, &changes, changed).unwrap(),
            genesis.state_root
        );
    }

    /// A state the node does not hold SHALL open no tries, leaving the roots to the
    /// cumulative application.
    #[tokio::test]
    async fn a_missing_base_state_opens_no_tries() {
        let (store, _) = store_at_genesis().await;
        assert!(
            SimulatedStateRoots::open(&store, H256::repeat_byte(0x42), SIMULATION_OVERLAY_BYTES)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sanitize_blocks_rejects_timestamp_overflow_instead_of_panicking() {
        let base = BlockHeader {
            number: 1,
            timestamp: 1_000,
            ..Default::default()
        };

        // Direct step overflow: block 1 sets time near u64::MAX, block 2 omits time (+12).
        let direct_err = sanitize_blocks(
            &base,
            vec![
                SimulationBlockSpec {
                    overrides: SimBlockOverrides {
                        time: Some(u64::MAX - 5),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                SimulationBlockSpec::default(),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(direct_err, SimulationError::InvalidParams(_)),
            "expected InvalidParams on direct timestamp overflow, got {direct_err:?}"
        );

        // Gap-block step overflow: block 1 sets time near u64::MAX, block 2 jumps number by 2.
        let gap_err = sanitize_blocks(
            &base,
            vec![
                SimulationBlockSpec {
                    overrides: SimBlockOverrides {
                        time: Some(u64::MAX - 5),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                SimulationBlockSpec {
                    overrides: SimBlockOverrides {
                        number: Some(4),
                        time: Some(u64::MAX),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ],
        )
        .unwrap_err();
        assert!(
            matches!(gap_err, SimulationError::InvalidParams(_)),
            "expected InvalidParams on gap timestamp overflow, got {gap_err:?}"
        );
    }
}

/// `eth_simulateV1` on inline-Merkle storage (`EthrexDB`), where a private branch of the base
/// block computes each simulated block's root, checked against the same request simulated on
/// in-memory storage, where the base state's tries compute it.
#[cfg(test)]
#[cfg(feature = "ethrexdb")]
mod inline_merkle_simulation_tests {
    use super::*;
    use crate::vm::synthetic_code;
    use ethrex_common::types::{Code, Genesis, GenesisAccount};
    use ethrex_storage::{EngineType, StoreConfig};
    use ethrex_vm::system_contracts::{
        BEACON_ROOTS_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, SYSTEM_ADDRESS,
        WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    };
    use std::path::Path;

    const SENDER: u64 = 0x5e5d;
    const STORE_CONTRACT: u64 = 0x5100;
    const OVERRIDDEN_CONTRACT: u64 = 0x5200;
    const FRESH_ACCOUNT: u64 = 0x5300;
    const DESTRUCTIBLE_CONTRACT: u64 = 0x5400;
    const RELOCATED_ECRECOVER: u64 = 0x5500;

    /// `SSTORE(calldata[0..32], calldata[32..64])`, then `LOG0` of 32 zero bytes.
    const STORE_AND_LOG: [u8; 13] = [
        0x60, 0x20, 0x35, // PUSH1 0x20 CALLDATALOAD
        0x60, 0x00, 0x35, // PUSH1 0x00 CALLDATALOAD
        0x55, // SSTORE
        0x60, 0x20, 0x60, 0x00, 0xa0, // PUSH1 0x20 PUSH1 0x00 LOG0
        0x00, // STOP
    ];

    fn address(low: u64) -> Address {
        Address::from_low_u64_be(low)
    }

    fn word(n: u64) -> U256 {
        U256::from(n)
    }

    /// `SELFDESTRUCT(CALLER)` without calldata, [`STORE_AND_LOG`] with it.
    fn destructible_code() -> Bytes {
        let mut code = vec![
            0x36, // CALLDATASIZE
            0x60, 0x06, // PUSH1 0x06
            0x57, // JUMPI
            0x33, // CALLER
            0xff, // SELFDESTRUCT
            0x5b, // JUMPDEST
        ];
        code.extend_from_slice(&STORE_AND_LOG);
        Bytes::from(code)
    }

    fn contract(code: Bytes, storage: &[(u64, u64)]) -> GenesisAccount {
        GenesisAccount {
            code,
            storage: storage
                .iter()
                .map(|(key, value)| (word(*key), word(*value)))
                .collect(),
            balance: U256::zero(),
            nonce: 1,
        }
    }

    fn funded() -> GenesisAccount {
        GenesisAccount {
            code: Bytes::new(),
            storage: Default::default(),
            balance: U256::from(10u128.pow(22)),
            nonce: 0,
        }
    }

    /// An L1 fixture genesis, Osaka or with Amsterdam and its system predeploys too, with a
    /// funded sender and a [`STORE_AND_LOG`] contract holding slots 1 and 2.
    fn l1_genesis(amsterdam: bool) -> Genesis {
        let path = if amsterdam {
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/l1-bal.json"
            )
        } else {
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/l1.json"
            )
        };
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        assert_eq!(genesis.config.amsterdam_time.is_some(), amsterdam);
        genesis.alloc.insert(address(SENDER), funded());
        genesis.alloc.insert(
            address(STORE_CONTRACT),
            contract(Bytes::from_static(&STORE_AND_LOG), &[(1, 0x11), (2, 0x22)]),
        );
        genesis
    }

    /// A Shanghai-only genesis, so `SELFDESTRUCT` removes a contract that existed before the
    /// transaction, with a funded sender and a destructible contract holding slots 1 and 2.
    fn pre_cancun_genesis() -> Genesis {
        let config = ChainConfig {
            chain_id: 1,
            homestead_block: Some(0),
            dao_fork_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            muir_glacier_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            arrow_glacier_block: Some(0),
            gray_glacier_block: Some(0),
            merge_netsplit_block: Some(0),
            terminal_total_difficulty: Some(U256::zero()),
            terminal_total_difficulty_passed: true,
            shanghai_time: Some(0),
            ..Default::default()
        };
        let mut genesis = Genesis {
            config,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            ..Default::default()
        };
        genesis.alloc.insert(address(SENDER), funded());
        genesis.alloc.insert(
            address(DESTRUCTIBLE_CONTRACT),
            contract(destructible_code(), &[(1, 1), (2, 2)]),
        );
        genesis
    }

    /// The same genesis in memory, where tries compute the simulated roots, and on
    /// `EthrexDB`, where a preview branch does.
    async fn stores(genesis: Genesis, dir: &Path) -> (Blockchain, Blockchain, Store, BlockHeader) {
        let mut memory = Store::new("", EngineType::InMemory).unwrap();
        memory.add_initial_state(genesis.clone()).await.unwrap();
        let mut inline = Store::new_with_config(
            dir,
            EngineType::EthrexDbHybrid,
            StoreConfig {
                rocksdb_block_cache_size: 32 * 1024 * 1024,
                ..Default::default()
            },
        )
        .unwrap();
        inline.add_initial_state(genesis).await.unwrap();
        assert!(inline.is_inline_merkle_v2());
        let base = inline.get_block_header(0).unwrap().unwrap();
        assert_eq!(memory.get_block_header(0).unwrap().unwrap(), base);
        (
            Blockchain::default_with_store(memory),
            Blockchain::default_with_store(inline.clone()),
            inline,
            base,
        )
    }

    /// A call of a [`STORE_AND_LOG`] contract writing `value` to `slot`; paying fees only
    /// when the request validates.
    fn store_call(to: u64, slot: u64, value: u64, validation: bool) -> GenericTransaction {
        store_call_at(address(to), slot, value, validation)
    }

    fn store_call_at(to: Address, slot: u64, value: u64, validation: bool) -> GenericTransaction {
        let mut input = vec![0u8; 64];
        input[..32].copy_from_slice(H256::from_low_u64_be(slot).as_bytes());
        input[32..].copy_from_slice(H256::from_low_u64_be(value).as_bytes());
        GenericTransaction {
            from: address(SENDER),
            to: TxKind::Call(to),
            gas: Some(200_000),
            input: Bytes::from(input),
            max_fee_per_gas: validation.then_some(U256::from(100_000_000_000u64)),
            max_priority_fee_per_gas: validation.then_some(U256::from(1u64)),
            ..Default::default()
        }
    }

    fn plain_call(to: u64, value: u64, input: Bytes, validation: bool) -> GenericTransaction {
        GenericTransaction {
            from: address(SENDER),
            to: TxKind::Call(address(to)),
            gas: Some(200_000),
            value: word(value),
            input,
            max_fee_per_gas: validation.then_some(U256::from(100_000_000_000u64)),
            max_priority_fee_per_gas: validation.then_some(U256::from(1u64)),
            ..Default::default()
        }
    }

    fn spec(calls: Vec<GenericTransaction>) -> SimulationBlockSpec {
        SimulationBlockSpec {
            calls,
            ..Default::default()
        }
    }

    fn with_overrides(
        spec: SimulationBlockSpec,
        overrides: impl IntoIterator<Item = (u64, StateOverride)>,
    ) -> SimulationBlockSpec {
        with_overrides_at(
            spec,
            overrides
                .into_iter()
                .map(|(at, override_)| (address(at), override_)),
        )
    }

    fn with_overrides_at(
        mut spec: SimulationBlockSpec,
        overrides: impl IntoIterator<Item = (Address, StateOverride)>,
    ) -> SimulationBlockSpec {
        spec.state_overrides = overrides.into_iter().collect();
        spec
    }

    fn request(
        base: &BlockHeader,
        blocks: Vec<SimulationBlockSpec>,
        validation: bool,
    ) -> SimulationRequest {
        SimulationRequest {
            base: base.clone(),
            blocks,
            validation,
            trace_transfers: false,
            gas_cap: 0,
            cancelled: None,
        }
    }

    /// Twelve chained mutating blocks: a storage reset by override in the first block and
    /// writes after it in the next ones, repeated writes to one slot within and across
    /// blocks, zero-value deletions, code, balance and nonce overrides, a relocated
    /// precompile, a value transfer, withdrawals, a block without calls, and two blocks
    /// filling a gap in the requested numbers.
    fn mutating_chain(base: &BlockHeader, validation: bool) -> Vec<SimulationBlockSpec> {
        let (code_hash, code) = synthetic_code(Bytes::from_static(&STORE_AND_LOG));
        let mut gapped = spec(vec![
            store_call(STORE_CONTRACT, 5, 0, validation),
            store_call(OVERRIDDEN_CONTRACT, 9, 9, validation),
        ]);
        gapped.overrides.number = Some(base.number + 7);
        let mut withdrawing = spec(vec![]);
        withdrawing.overrides.withdrawals = vec![Withdrawal {
            index: 0,
            validator_index: 1,
            address: address(FRESH_ACCOUNT),
            amount: 5,
        }];
        let mut ecrecover_input = vec![0u8; 128];
        ecrecover_input[63] = 27;
        vec![
            with_overrides(
                spec(vec![
                    store_call(STORE_CONTRACT, 6, 6, validation),
                    store_call(OVERRIDDEN_CONTRACT, 1, 1, validation),
                ]),
                [
                    (
                        STORE_CONTRACT,
                        StateOverride {
                            storage_mode: StorageMode::Replace(
                                [(H256::from_low_u64_be(5), word(5))].into(),
                            ),
                            ..Default::default()
                        },
                    ),
                    (
                        OVERRIDDEN_CONTRACT,
                        StateOverride {
                            code: Some((code_hash, code)),
                            balance: Some(word(10u64.pow(18))),
                            ..Default::default()
                        },
                    ),
                ],
            ),
            spec(vec![
                store_call(STORE_CONTRACT, 1, 0x111, validation),
                store_call(STORE_CONTRACT, 1, 0x112, validation),
                store_call(OVERRIDDEN_CONTRACT, 1, 2, validation),
            ]),
            spec(vec![
                store_call(STORE_CONTRACT, 2, 0x222, validation),
                store_call(STORE_CONTRACT, 6, 0, validation),
            ]),
            spec(vec![]),
            gapped,
            with_overrides(
                spec(vec![
                    plain_call(
                        RELOCATED_ECRECOVER,
                        0,
                        Bytes::from(ecrecover_input),
                        validation,
                    ),
                    plain_call(FRESH_ACCOUNT, 1, Bytes::new(), validation),
                ]),
                [
                    (
                        1,
                        StateOverride {
                            move_precompile_to: Some(address(RELOCATED_ECRECOVER)),
                            ..Default::default()
                        },
                    ),
                    (
                        FRESH_ACCOUNT,
                        StateOverride {
                            balance: Some(word(7)),
                            ..Default::default()
                        },
                    ),
                ],
            ),
            spec(vec![
                store_call(STORE_CONTRACT, 7, 7, validation),
                store_call(OVERRIDDEN_CONTRACT, 1, 0, validation),
            ]),
            with_overrides(
                spec(vec![store_call(STORE_CONTRACT, 8, 8, validation)]),
                [(
                    SENDER,
                    StateOverride {
                        nonce: Some(100),
                        ..Default::default()
                    },
                )],
            ),
            withdrawing,
            spec(vec![store_call(STORE_CONTRACT, 1, 0x113, validation)]),
        ]
    }

    /// Both simulations SHALL agree on every block: header (state root, BAL commitment and
    /// the rest), hash, body, receipts, logs and per-call results.
    fn assert_same_blocks(memory: &[SimulatedBlock], inline: &[SimulatedBlock]) {
        assert_eq!(memory.len(), inline.len());
        for (index, (memory, inline)) in memory.iter().zip(inline).enumerate() {
            assert_eq!(
                memory.block.header.state_root, inline.block.header.state_root,
                "block {index} state root"
            );
            assert_eq!(
                memory.block.hash(),
                inline.block.hash(),
                "block {index} hash"
            );
            assert_eq!(
                format!("{memory:?}"),
                format!("{inline:?}"),
                "block {index}"
            );
        }
    }

    /// Every way to run blocks other than [`Strategy::BLOCK_BY_BLOCK`].
    fn other_strategies() -> impl Iterator<Item = Strategy> {
        (1..8)
            .map(|bits| Strategy {
                keeps_evm: bits & 1 != 0,
                native_system_contracts: bits & 2 != 0,
                runs_ahead: bits & 4 != 0,
            })
            // Running ahead takes native system contracts.
            .filter(|strategy| strategy.native_system_contracts || !strategy.runs_ahead)
    }

    /// The answer to `request` block by block on tries, the plainest way there is, after
    /// checking that every other strategy, on both storages, gives the same, an error included,
    /// and what the fastest one did on inline-Merkle storage.
    fn simulate_every_way(
        memory: &Blockchain,
        inline: &Blockchain,
        request: &SimulationRequest,
    ) -> (Result<Vec<SimulatedBlock>, String>, RunStats) {
        let run = |blockchain: &Blockchain, strategy| match blockchain.simulate_v1_with(
            request.clone(),
            strategy,
            SIMULATION_OVERLAY_BYTES,
        ) {
            Ok((blocks, stats)) => (Ok(blocks), stats),
            Err(error) => (Err(format!("{error:?}")), RunStats::default()),
        };
        let (reference, stats) = run(memory, Strategy::BLOCK_BY_BLOCK);
        if let Ok(blocks) = &reference {
            assert_eq!(
                stats,
                RunStats {
                    evms: blocks.len(),
                    ..Default::default()
                }
            );
        }
        let mut fastest = RunStats::default();
        for (blockchain, storage) in [(memory, "tries"), (inline, "branch")] {
            for strategy in std::iter::once(Strategy::BLOCK_BY_BLOCK).chain(other_strategies()) {
                let (answer, stats) = run(blockchain, strategy);
                match (&reference, &answer) {
                    (Ok(expected), Ok(simulated)) => assert_same_blocks(expected, simulated),
                    _ => assert_eq!(
                        format!("{reference:?}"),
                        format!("{answer:?}"),
                        "{storage} {strategy:?}"
                    ),
                }
                if storage == "branch" && strategy == Strategy::FASTEST {
                    fastest = stats;
                }
            }
        }
        (reference, fastest)
    }

    /// The canonical state SHALL be exactly as before the simulation.
    fn assert_untouched(store: &Store, head: Option<(u64, H256, H256)>, base: &BlockHeader) {
        assert_eq!(store.inline_merkle_v2_head_block(), head);
        assert_eq!(store.inline_merkle_v2_head_root(), Some(base.state_root));
    }

    async fn assert_mutating_chain_agrees(amsterdam: bool, validation: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(l1_genesis(amsterdam), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let blocks = mutating_chain(&base, validation);
        let request = request(&base, blocks, validation);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        assert_eq!(simulated.len(), 12);
        for (index, block) in simulated.iter().enumerate() {
            assert!(
                block.calls.iter().all(|call| call.success),
                "block {index}: {:?}",
                block.calls
            );
            assert_eq!(
                block.block.header.block_access_list_hash.is_some(),
                amsterdam,
                "block {index}"
            );
        }
        let roots: std::collections::BTreeSet<H256> = simulated
            .iter()
            .map(|block| block.block.header.state_root)
            .collect();
        assert_eq!(roots.len(), simulated.len(), "every block changes state");
        assert!(!roots.contains(&base.state_root));
        assert_untouched(&store, head, &base);
        assert_eq!(
            store
                .get_storage_at_root(
                    base.state_root,
                    address(STORE_CONTRACT),
                    H256::from_low_u64_be(1)
                )
                .unwrap(),
            Some(word(0x11))
        );
    }

    #[tokio::test]
    async fn mutating_chain_roots_match_the_tries_without_validation() {
        assert_mutating_chain_agrees(false, false).await;
    }

    #[tokio::test]
    async fn mutating_chain_roots_match_the_tries_with_validation() {
        assert_mutating_chain_agrees(false, true).await;
    }

    #[tokio::test]
    async fn amsterdam_chain_roots_and_access_lists_match_the_tries_without_validation() {
        assert_mutating_chain_agrees(true, false).await;
    }

    #[tokio::test]
    async fn amsterdam_chain_roots_and_access_lists_match_the_tries_with_validation() {
        assert_mutating_chain_agrees(true, true).await;
    }

    const LOGGING_CONTRACT: u64 = 0x5700;
    const REVERTING_CONTRACT: u64 = 0x5800;
    const BLOCK_HASH_CONTRACT: u64 = 0x5900;

    /// `LOG2` of no data with the caller and the value sent as topics.
    const LOG_VALUE: [u8; 8] = [
        0x34, 0x33, // CALLVALUE CALLER
        0x60, 0x00, 0x60, 0x00, 0xa2, // PUSH1 0x00 PUSH1 0x00 LOG2
        0x00, // STOP
    ];
    /// `LOG1` with topic `0x77`, then `REVERT` with 32 zero bytes.
    const LOG_AND_REVERT: [u8; 12] = [
        0x60, 0x77, 0x60, 0x00, 0x60, 0x00, 0xa1, // PUSH1 0x77 PUSH1 0x00 PUSH1 0x00 LOG1
        0x60, 0x20, 0x60, 0x00, 0xfd, // PUSH1 0x20 PUSH1 0x00 REVERT
    ];
    /// Returns `BLOCKHASH(calldata[0..32])`.
    const RETURN_BLOCK_HASH: [u8; 12] = [
        0x60, 0x00, 0x35, 0x40, // PUSH1 0x00 CALLDATALOAD BLOCKHASH
        0x60, 0x00, 0x52, // PUSH1 0x00 MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 0x20 PUSH1 0x00 RETURN
    ];

    /// Eight chained blocks, each overriding the storage of [`STORE_CONTRACT`] in another way
    /// and then writing `(slot, value)` to it, followed by a logging value transfer, a call
    /// that logs and reverts, and a read of the parent's hash.
    fn overriding_chain(base: &BlockHeader, validation: bool) -> Vec<SimulationBlockSpec> {
        [
            (StorageMode::Replace(slots(&[(5, 5)])), (6, 6)),
            (StorageMode::Diff(slots(&[(7, 7)])), (5, 0)),
            (StorageMode::Diff(slots(&[(6, 0), (8, 8)])), (1, 1)),
            (StorageMode::Diff(slots(&[(8, 0)])), (7, 0)),
            (StorageMode::Replace(slots(&[])), (2, 2)),
            (StorageMode::Diff(slots(&[(2, 0), (3, 0)])), (2, 3)),
            (StorageMode::Replace(slots(&[(8, 8)])), (8, 0)),
            (StorageMode::None, (9, 9)),
        ]
        .into_iter()
        .zip(base.number..)
        .map(|((storage_mode, (slot, value)), parent)| {
            let parent = Bytes::copy_from_slice(H256::from_low_u64_be(parent).as_bytes());
            with_overrides(
                spec(vec![
                    store_call(STORE_CONTRACT, slot, value, validation),
                    plain_call(LOGGING_CONTRACT, 3, Bytes::new(), validation),
                    plain_call(REVERTING_CONTRACT, 0, Bytes::new(), validation),
                    plain_call(BLOCK_HASH_CONTRACT, 0, parent, validation),
                ]),
                [
                    (STORE_CONTRACT, storage_override(storage_mode)),
                    (
                        FRESH_ACCOUNT,
                        StateOverride {
                            balance: Some(word(slot)),
                            ..Default::default()
                        },
                    ),
                ],
            )
        })
        .collect()
    }

    /// Eight blocks of storage overrides, writes, logs, reverts and `BLOCKHASH` reads SHALL
    /// simulate the same on both storages, with and without validation and transfer tracing,
    /// before and after Amsterdam. In each, the header's bloom and receipts root SHALL be
    /// those of the logs the successful calls left without the traced transfers, a reverted
    /// call SHALL leave no logs, and `BLOCKHASH` SHALL give the parent's hash, which is the
    /// one the parent is returned with.
    #[tokio::test]
    async fn overriding_chain_matches_the_tries_and_its_own_logs_and_hashes() {
        for amsterdam in [false, true] {
            let mut genesis = l1_genesis(amsterdam);
            for (at, code) in [
                (LOGGING_CONTRACT, LOG_VALUE.as_slice()),
                (REVERTING_CONTRACT, LOG_AND_REVERT.as_slice()),
                (BLOCK_HASH_CONTRACT, RETURN_BLOCK_HASH.as_slice()),
            ] {
                genesis
                    .alloc
                    .insert(address(at), contract(Bytes::copy_from_slice(code), &[]));
            }
            let dir = tempfile::tempdir().unwrap();
            let (memory, inline, store, base) = stores(genesis, dir.path()).await;
            let head = store.inline_merkle_v2_head_block();
            for (validation, trace_transfers) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let request = SimulationRequest {
                    trace_transfers,
                    ..request(&base, overriding_chain(&base, validation), validation)
                };
                let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
                assert_eq!(simulated.len(), 8);

                let mut parent_hash = base.hash();
                for simulated in &simulated {
                    let header = &simulated.block.header;
                    assert_eq!(
                        simulated.block_hash,
                        header.compute_block_hash(&NativeCrypto)
                    );
                    assert_eq!(header.parent_hash, parent_hash);
                    let [stored, logged, reverted, hash] = simulated.calls.as_slice() else {
                        panic!("{:?}", simulated.calls);
                    };
                    assert!(stored.success && logged.success && hash.success);
                    assert_eq!(hash.return_data.as_ref(), parent_hash.as_bytes());
                    assert!(!reverted.success && reverted.logs.is_empty());
                    assert!(
                        matches!(
                            &reverted.error,
                            Some(SimulatedCallError::Revert { output }) if output.len() == 32
                        ),
                        "{reverted:?}"
                    );
                    assert_eq!(
                        logged
                            .logs
                            .iter()
                            .any(|log| log.address == TRACE_TRANSFER_ADDRESS),
                        trace_transfers
                    );

                    let kept = |call: &SimulatedCallResult| -> Vec<Log> {
                        let logs = call.logs.iter();
                        logs.filter(|log| log.address != TRACE_TRANSFER_ADDRESS)
                            .cloned()
                            .collect()
                    };
                    let block_logs: Vec<Log> = simulated.calls.iter().flat_map(kept).collect();
                    assert!(block_logs.len() >= 2);
                    assert_eq!(
                        header.logs_bloom,
                        ethrex_common::types::bloom_from_logs(&block_logs, &NativeCrypto)
                    );
                    assert_eq!(
                        header.receipts_root,
                        ethrex_common::types::compute_receipts_root(
                            &simulated.receipts,
                            &NativeCrypto
                        )
                    );
                    for (receipt, call) in simulated.receipts.iter().zip(&simulated.calls) {
                        assert_eq!(receipt.succeeded, call.success);
                        assert_eq!(receipt.logs, kept(call));
                    }
                    parent_hash = simulated.block_hash;
                }
            }
            assert_untouched(&store, head, &base);
        }
    }

    /// Code that stores `BLOCKHASH(calldata[0..32])` in slot 1 and returns it.
    const STORE_BLOCK_HASH: [u8; 17] = [
        0x60, 0x00, 0x35, 0x40, // PUSH1 0x00 CALLDATALOAD BLOCKHASH
        0x80, 0x60, 0x01, 0x55, // DUP1 PUSH1 0x01 SSTORE
        0x60, 0x00, 0x52, // PUSH1 0x00 MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 0x20 PUSH1 0x00 RETURN
        0x00,
    ];

    /// Code that asks the EIP-2935 contract for the hash of block `calldata[0..32]`, stores it in
    /// slot 1 and returns it.
    fn store_history_code() -> Bytes {
        let mut code = vec![
            0x60, 0x20, 0x60, 0x00, 0x60, 0x00, 0x37, // CALLDATACOPY(0, 0, 32)
            0x60, 0x20, 0x60, 0x00, 0x60, 0x20, 0x60, 0x00, // out (0, 32), in (0, 32)
            0x73, // PUSH20
        ];
        code.extend_from_slice(HISTORY_STORAGE_ADDRESS.address.as_bytes());
        code.extend_from_slice(&[
            0x5a, 0xfa, 0x50, // GAS STATICCALL POP
            0x60, 0x00, 0x51, 0x60, 0x01, 0x55, // SSTORE(1, MLOAD(0))
            0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
        ]);
        code.into()
    }

    const HASH_READER: u64 = 0x5a00;

    fn block_word(number: u64) -> Bytes {
        Bytes::copy_from_slice(H256::from_low_u64_be(number).as_bytes())
    }

    /// An L1 genesis with `code` at [`HASH_READER`].
    fn genesis_with_reader(amsterdam: bool, code: Bytes) -> Genesis {
        let mut genesis = l1_genesis(amsterdam);
        genesis
            .alloc
            .insert(address(HASH_READER), contract(code, &[]));
        genesis
    }

    /// A block that looks for the hash of a simulated block before it, through `BLOCKHASH` or
    /// the EIP-2935 contract, SHALL get exactly the hash that block is returned with, and store
    /// it, however the blocks are run: on a branch the first one to look is run again after the
    /// roots of the blocks before it, and none runs ahead after it. One that only looks for the
    /// hash of a real block SHALL not be run again when it uses `BLOCKHASH`.
    #[tokio::test]
    async fn a_block_that_looks_for_a_simulated_hash_gets_the_real_one() {
        for (name, code) in [
            ("BLOCKHASH", Bytes::from_static(&STORE_BLOCK_HASH)),
            ("EIP-2935", store_history_code()),
        ] {
            for validation in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (memory, inline, store, base) =
                    stores(genesis_with_reader(false, code.clone()), dir.path()).await;
                let head = store.inline_merkle_v2_head_block();
                let write = |n: u64| store_call(STORE_CONTRACT, n, n, validation);
                let read = |n: u64| plain_call(HASH_READER, 0, block_word(n), validation);
                let blocks = vec![
                    spec(vec![write(1)]),
                    spec(vec![write(2), read(1), write(3)]),
                    spec(vec![write(4)]),
                    spec(vec![read(3), read(2), read(1)]),
                    spec(vec![write(5)]),
                ];
                let (answer, stats) =
                    simulate_every_way(&memory, &inline, &request(&base, blocks, validation));
                let blocks = answer.unwrap();
                let hash = |number: usize| blocks[number - 1].block_hash;
                assert_eq!(blocks[1].calls[1].return_data.as_ref(), hash(1).as_bytes());
                for (call, number) in blocks[3].calls.iter().zip([3, 2, 1]) {
                    assert_eq!(call.return_data.as_ref(), hash(number).as_bytes(), "{name}");
                }
                assert_eq!(
                    stats,
                    RunStats {
                        evms: 2,
                        blocks_ahead: 0,
                        reruns: 1
                    },
                    "{name}"
                );

                // The hash of the base block is known all along.
                let blocks = vec![
                    spec(vec![write(1)]),
                    spec(vec![read(base.number)]),
                    spec(vec![write(2)]),
                ];
                let (answer, stats) =
                    simulate_every_way(&memory, &inline, &request(&base, blocks, validation));
                let blocks = answer.unwrap();
                assert_eq!(
                    blocks[1].calls[0].return_data.as_ref(),
                    base.hash().as_bytes()
                );
                assert_eq!(stats.reruns, usize::from(name != "BLOCKHASH"));
                assert_untouched(&store, head, &base);
            }
        }
    }

    /// The EIP-2935 slot of a block's parent SHALL hold its hash after the simulation of blocks
    /// run ahead, for later calls to read: a call in the last of many blocks, all but it
    /// looking for nothing, SHALL find the hash of each of them there.
    #[tokio::test]
    async fn hashes_of_blocks_run_ahead_reach_the_history_contract() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) =
            stores(genesis_with_reader(false, store_history_code()), dir.path()).await;
        let mut blocks: Vec<_> = (1..8)
            .map(|n| spec(vec![store_call(STORE_CONTRACT, n, n, false)]))
            .collect();
        blocks.push(spec(
            (0..8)
                .map(|n| plain_call(HASH_READER, 0, block_word(n), false))
                .collect(),
        ));
        blocks.push(spec(vec![store_call(STORE_CONTRACT, 9, 9, false)]));
        let (answer, stats) = simulate_every_way(&memory, &inline, &request(&base, blocks, false));
        let blocks = answer.unwrap();
        for (number, call) in blocks[7].calls.iter().enumerate() {
            let expected = match number {
                0 => base.hash(),
                _ => blocks[number - 1].block_hash,
            };
            assert_eq!(call.return_data.as_ref(), expected.as_bytes(), "{number}");
        }
        assert_eq!(
            stats,
            RunStats {
                evms: 2,
                blocks_ahead: 6,
                reruns: 1
            }
        );
    }

    /// A call from the system address to the EIP-2935 contract stores its input where the block's
    /// system call stored the parent's hash. In a block run ahead that hash is not there yet, so
    /// the block SHALL be run again, and later reads SHALL find the input in place of the hash.
    #[tokio::test]
    async fn a_history_write_from_the_system_address_is_made_over_the_parent_hash() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) =
            stores(genesis_with_reader(false, store_history_code()), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let written = H256::repeat_byte(0x5a);
        let write = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, n, false)]);
        let blocks = vec![
            write(1),
            write(2),
            write(3),
            spec(vec![GenericTransaction {
                from: SYSTEM_ADDRESS,
                to: TxKind::Call(HISTORY_STORAGE_ADDRESS.address),
                ..plain_call(0, 0, Bytes::copy_from_slice(written.as_bytes()), false)
            }]),
            write(4),
            spec(
                (1..6)
                    .map(|n| plain_call(HASH_READER, 0, block_word(n), false))
                    .collect(),
            ),
        ];
        let (answer, stats) = simulate_every_way(&memory, &inline, &request(&base, blocks, false));
        let blocks = answer.unwrap();
        assert!(blocks[3].calls[0].success);
        for (index, call) in blocks[5].calls.iter().enumerate() {
            // The fourth block's parent is the third one.
            let expected = if index == 2 {
                written
            } else {
                blocks[index].block_hash
            };
            assert_eq!(call.return_data.as_ref(), expected.as_bytes(), "{index}");
        }
        assert_eq!(
            stats,
            RunStats {
                evms: 2,
                blocks_ahead: 2,
                reruns: 1
            }
        );
        assert_untouched(&store, head, &base);
    }

    /// Eight mutating blocks that look for no hash SHALL all run on one EVM, every one but the
    /// first ahead of its parent's hash where the fork lets it, with the answer block by block.
    #[tokio::test]
    async fn blocks_that_look_for_no_hash_run_ahead_on_one_evm() {
        for amsterdam in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (memory, inline, store, base) = stores(l1_genesis(amsterdam), dir.path()).await;
            let head = store.inline_merkle_v2_head_block();
            for validation in [false, true] {
                let blocks: Vec<_> = (0..8)
                    .map(|n| {
                        with_overrides(
                            spec(vec![
                                store_call(STORE_CONTRACT, n, n + 1, validation),
                                store_call(STORE_CONTRACT, 100, n + 1, validation),
                                plain_call(FRESH_ACCOUNT, n, Bytes::new(), validation),
                            ]),
                            [(
                                STORE_CONTRACT,
                                storage_override(StorageMode::Diff(slots(&[(50 + n, 1)]))),
                            )],
                        )
                    })
                    .collect();
                let (answer, stats) =
                    simulate_every_way(&memory, &inline, &request(&base, blocks, validation));
                assert_eq!(answer.unwrap().len(), 8);
                assert_eq!(
                    stats,
                    RunStats {
                        evms: 1,
                        // An Amsterdam block's access list holds its parent's hash.
                        blocks_ahead: if amsterdam { 0 } else { 7 },
                        reruns: 0
                    }
                );
            }
            assert_untouched(&store, head, &base);
        }
    }

    /// Runs `blocks` every way, expecting them to succeed, and returns the answer.
    async fn answer_every_way(
        genesis: Genesis,
        blocks: impl FnOnce(&BlockHeader) -> Vec<SimulationBlockSpec>,
    ) -> (Vec<SimulatedBlock>, RunStats) {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(genesis, dir.path()).await;
        let request = request(&base, blocks(&base), false);
        let (answer, stats) = simulate_every_way(&memory, &inline, &request);
        (answer.unwrap(), stats)
    }

    /// An account destroyed in one block SHALL be gone in the next: without code, storage,
    /// balance or existence, not as it was in the base state; and one re-created there SHALL
    /// have none of its old storage, through later blocks too.
    #[tokio::test]
    async fn a_destroyed_account_stays_destroyed_in_the_next_block() {
        const INSPECTOR: u64 = 0x5b00;
        // Returns EXTCODEHASH, EXTCODESIZE and BALANCE of calldata[0..32].
        let inspect = Bytes::from_static(&[
            0x60, 0x00, 0x35, 0x3f, 0x60, 0x00, 0x52, // MSTORE(0, EXTCODEHASH(a))
            0x60, 0x00, 0x35, 0x3b, 0x60, 0x20, 0x52, // MSTORE(32, EXTCODESIZE(a))
            0x60, 0x00, 0x35, 0x31, 0x60, 0x40, 0x52, // MSTORE(64, BALANCE(a))
            0x60, 0x60, 0x60, 0x00, 0xf3, // RETURN(0, 96)
        ]);
        let inspected = || plain_call(INSPECTOR, 0, block_word(DESTRUCTIBLE_CONTRACT), false);
        let destroy = || plain_call(DESTRUCTIBLE_CONTRACT, 0, Bytes::new(), false);
        let mut genesis = pre_cancun_genesis();
        genesis
            .alloc
            .insert(address(INSPECTOR), contract(inspect, &[]));
        genesis
            .alloc
            .get_mut(&address(DESTRUCTIBLE_CONTRACT))
            .unwrap()
            .balance = word(1_000);
        let (hash, code) = synthetic_code(destructible_code());
        let recreated = StateOverride {
            code: Some((hash, code)),
            ..Default::default()
        };
        let (blocks, stats) = answer_every_way(genesis, |_| {
            vec![
                spec(vec![inspected(), destroy()]),
                spec(vec![inspected()]),
                // It has no code now, so this sends it nothing and changes nothing.
                spec(vec![destroy(), inspected()]),
                with_overrides(
                    spec(vec![
                        inspected(),
                        store_call(DESTRUCTIBLE_CONTRACT, 3, 3, false),
                    ]),
                    [(DESTRUCTIBLE_CONTRACT, recreated)],
                ),
                spec(vec![store_call(DESTRUCTIBLE_CONTRACT, 1, 0, false)]),
                spec(vec![destroy(), inspected()]),
                spec(vec![inspected()]),
            ]
        })
        .await;
        let seen = |block: usize, call: usize| {
            let data = &blocks[block].calls[call].return_data;
            [0, 32, 64].map(|at| U256::from_big_endian(&data[at..at + 32]))
        };
        let code_hash = U256::from_big_endian(hash.as_bytes());
        let length = U256::from(destructible_code().len());
        let gone = [U256::zero(); 3];
        assert_eq!(seen(0, 0), [code_hash, length, word(1_000)]);
        assert_eq!(seen(1, 0), gone);
        assert_eq!(seen(2, 1), gone);
        assert_eq!(seen(3, 0), [code_hash, length, U256::zero()]);
        assert_eq!(seen(6, 0), gone);
        assert_eq!((stats.evms, stats.reruns), (1, 0));
        // Destroyed again, the account leaves the state it left the first time but for the
        // sender's nonce and balance; the storage written in between is gone.
        assert_ne!(
            blocks[3].block.header.state_root,
            blocks[5].block.header.state_root
        );
    }

    /// An authorization delegating to `contract` and the account that signed it. Any valid
    /// signature is that of some account, so this takes the first there is.
    fn delegation_to(contract: Address) -> (AuthorizationTuple, Address) {
        (1u64..)
            .find_map(|r| {
                let authorization = AuthorizationTuple {
                    chain_id: U256::zero(),
                    address: contract,
                    nonce: 0,
                    y_parity: U256::zero(),
                    r_signature: word(r),
                    s_signature: word(1),
                };
                let signer =
                    ethrex_levm::utils::eip7702_recover_address(&authorization, &NativeCrypto);
                Some((authorization, signer.unwrap()?))
            })
            .unwrap()
    }

    /// Delegating an account that exists refunds gas (EIP-7702), so whether one does in a block
    /// shows in the gas of a call that delegates it. An account the block before created, or
    /// an override emptied, after it was already read there, SHALL exist or not as it does to
    /// a new EVM.
    #[tokio::test]
    async fn accounts_exist_in_the_next_block_as_the_state_has_them() {
        let (authorization, authority) = delegation_to(address(STORE_CONTRACT));
        let delegate = || GenericTransaction {
            authorization_list: Some(vec![(&authorization).into()]),
            ..plain_call(FRESH_ACCOUNT, 0, Bytes::new(), false)
        };
        let send = |value| GenericTransaction {
            to: TxKind::Call(authority),
            ..plain_call(0, value, Bytes::new(), false)
        };
        let with_balance = |balance| StateOverride {
            balance: Some(word(balance)),
            ..Default::default()
        };
        let mut gas = Vec::new();
        for (balance, blocks) in [
            // Absent, read or not.
            (0, vec![spec(vec![]), spec(vec![delegate()])]),
            (0, vec![spec(vec![send(0)]), spec(vec![delegate()])]),
            // Emptied by an override, after a block that read it.
            (
                5,
                vec![
                    spec(vec![send(0)]),
                    with_overrides_at(spec(vec![delegate()]), [(authority, with_balance(0))]),
                ],
            ),
            // There all along, and created in the block before after being read as absent.
            (5, vec![spec(vec![]), spec(vec![delegate()])]),
            (
                0,
                vec![spec(vec![send(0), send(1)]), spec(vec![delegate()])],
            ),
        ] {
            let mut genesis = l1_genesis(false);
            if balance > 0 {
                genesis.alloc.insert(
                    authority,
                    GenesisAccount {
                        balance: word(balance),
                        ..funded()
                    },
                );
            }
            let (answer, _) = answer_every_way(genesis, |_| blocks).await;
            assert!(answer[1].calls[0].success);
            gas.push(answer[1].calls[0].gas_used);
        }
        assert_eq!((gas[1], gas[2], gas[4]), (gas[0], gas[0], gas[3]));
        assert!(gas[3] < gas[0], "{gas:?}");
    }

    /// Whatever keeps a block from running ahead SHALL only make the ones before it get their
    /// roots first: overrides of the EIP-2935 contract, of its code or its storage, a
    /// precompile moved to it, an override that may empty an account's storage, and a block
    /// that zeroes the last slots known of one.
    #[tokio::test]
    async fn blocks_that_cannot_run_ahead_wait_for_the_ones_before() {
        let history = HISTORY_STORAGE_ADDRESS.address;
        let write = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, n, false)]);
        let at_history = |override_| with_overrides_at(write(9), [(history, override_)]);
        let moved = StateOverride {
            move_precompile_to: Some(history),
            ..Default::default()
        };
        let cases = [
            // The code stays for the blocks after, which cannot run ahead either.
            (at_history(code_override(&STORE_AND_LOG)), 2),
            (
                at_history(storage_override(StorageMode::Diff(slots(&[(1, 7)])))),
                4,
            ),
            (
                at_history(storage_override(StorageMode::Replace(slots(&[])))),
                4,
            ),
            (
                at_history(StateOverride {
                    balance: Some(word(3)),
                    ..Default::default()
                }),
                4,
            ),
            (with_overrides(write(9), [(2, moved)]), 4),
            (
                with_overrides(
                    write(9),
                    [(
                        STORE_CONTRACT,
                        storage_override(StorageMode::Diff(slots(&[(1, 0)]))),
                    )],
                ),
                4,
            ),
            (write(9), 5),
        ];
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(l1_genesis(false), dir.path()).await;
        for (index, (block, ahead)) in cases.into_iter().enumerate() {
            let blocks = vec![write(3), write(4), write(5), block, write(6), write(7)];
            let (answer, stats) =
                simulate_every_way(&memory, &inline, &request(&base, blocks, false));
            assert_eq!(answer.unwrap().len(), 6);
            assert_eq!(
                stats,
                RunStats {
                    evms: 1,
                    blocks_ahead: ahead,
                    reruns: 0
                },
                "case {index}"
            );
        }

        // Slots 1 and 2 are all the contract holds: after the second block only its trie tells
        // that it has none left.
        let zero = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, 0, false)]);
        let blocks = vec![zero(1), zero(2), write(3), write(4)];
        let (_, stats) = simulate_every_way(&memory, &inline, &request(&base, blocks, false));
        assert_eq!((stats.blocks_ahead, stats.reruns), (1, 0));
    }

    /// A system contract overridden after the first block SHALL do from then on what the
    /// override makes it do, although the one EVM that runs every block has the canonical one
    /// cached from the system calls before: other code runs at each system call, and a request
    /// queue that is no longer idle hands over its requests.
    #[tokio::test]
    async fn system_contracts_overridden_in_a_later_block_are_interpreted_on_the_kept_evm() {
        // Adds one to slot 0xffff, which no canonical contract uses, and returns it.
        const COUNTER: [u8; 18] = [
            0x61, 0xff, 0xff, 0x54, // PUSH2 0xffff SLOAD
            0x60, 0x01, 0x01, 0x80, // PUSH1 0x01 ADD DUP1
            0x61, 0xff, 0xff, 0x55, // PUSH2 0xffff SSTORE
            0x5f, 0x52, // PUSH0 MSTORE
            0x60, 0x20, 0x5f, 0xf3, // PUSH1 0x20 PUSH0 RETURN
        ];
        let withdrawal = WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address;
        let consolidation = CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address;
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let write = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, n, false)]);
        let run = |contract, override_, blocks: [SimulationBlockSpec; 2], blocks_ahead| {
            let [overridden, last] = blocks;
            let blocks = vec![
                write(1),
                with_overrides_at(overridden, [(contract, override_)]),
                last,
            ];
            let (answer, stats) =
                simulate_every_way(&memory, &inline, &request(&base, blocks, false));
            assert_eq!(
                stats,
                RunStats {
                    evms: 1,
                    blocks_ahead,
                    reruns: 0
                },
                "{contract}"
            );
            answer.unwrap()
        };

        // The system call counts once a block, before its call or after it.
        for (contract, counts, blocks_ahead) in [
            (BEACON_ROOTS_ADDRESS.address, [2, 4], 2),
            (HISTORY_STORAGE_ADDRESS.address, [2, 4], 0),
            (withdrawal, [1, 3], 2),
            (consolidation, [1, 3], 2),
        ] {
            let count = || {
                spec(vec![GenericTransaction {
                    to: TxKind::Call(contract),
                    ..plain_call(0, 0, Bytes::new(), false)
                }])
            };
            let blocks = run(
                contract,
                code_override(&COUNTER),
                [count(), count()],
                blocks_ahead,
            );
            let counted =
                [1, 2].map(|block| U256::from_big_endian(&blocks[block].calls[0].return_data));
            assert_eq!(counted, counts.map(word), "{contract}");
        }

        // One request queued: a count and a tail of one, and what it holds from slot 4 on.
        let queue = slots(&[(1, 1), (3, 1), (4, 4), (5, 5), (6, 6), (7, 7)]);
        for contract in [withdrawal, consolidation] {
            for storage_mode in [
                StorageMode::Diff(queue.clone()),
                StorageMode::Replace(queue.clone()),
            ] {
                let blocks = run(
                    contract,
                    storage_override(storage_mode),
                    [write(2), write(3)],
                    2,
                );
                let requested = blocks
                    .iter()
                    .map(|block| block.block.header.requests_hash != Some(*DEFAULT_REQUESTS_HASH));
                assert_eq!(
                    requested.collect::<Vec<_>>(),
                    [false, true, false],
                    "{contract}"
                );
            }
        }
        assert_untouched(&store, head, &base);
    }

    /// A request SHALL fail with the error it fails with block by block: a call refused in a
    /// block run ahead, also one refused only because of a hash the block looked for, does not
    /// hide or take the place of anything.
    #[tokio::test]
    async fn errors_are_those_of_running_block_by_block() {
        // Sends its whole balance to the sender only if BLOCKHASH(1) is zero.
        let drain_on_zero = Bytes::from_static(&[
            0x60, 0x01, 0x40, 0x60, 0x16, 0x57, // JUMPI(0x16, BLOCKHASH(1))
            0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, // out and in
            0x47, 0x33, 0x5a, 0xf1, 0x50, 0x00, 0x00, 0x00, // CALL(GAS, CALLER, SELFBALANCE)
            0x5b, 0x00, // JUMPDEST STOP
        ]);
        let mut genesis = genesis_with_reader(false, drain_on_zero);
        genesis
            .alloc
            .get_mut(&address(HASH_READER))
            .unwrap()
            .balance = word(500);
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(genesis, dir.path()).await;
        let write = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, n, false)]);
        let look = || plain_call(HASH_READER, 0, Bytes::new(), false);
        let pays = |from: Address, value: u64| GenericTransaction {
            from,
            ..plain_call(FRESH_ACCOUNT, value, Bytes::new(), false)
        };
        let refused = |blocks| {
            simulate_every_way(&memory, &inline, &request(&base, blocks, false))
                .0
                .unwrap_err()
        };
        let broke = address(0x77);
        let error = refused(vec![write(1), write(2), spec(vec![pays(broke, 1)])]);
        assert!(error.contains("InsufficientAccountFunds"), "{error}");

        // The reader keeps its balance when it sees the real hash, so its call after that is
        // paid for; on the wrong one it would be refused, and the request with it.
        let blocks = vec![
            write(1),
            spec(vec![look(), pays(address(HASH_READER), 500)]),
        ];
        let (answer, stats) = simulate_every_way(&memory, &inline, &request(&base, blocks, false));
        assert_eq!(answer.unwrap()[1].calls.len(), 2);
        assert_eq!(stats.reruns, 1);
    }

    /// A withdrawal that takes a balance past 256 bits SHALL fail the request, and one that
    /// takes it to the largest one SHALL leave exactly that, in the first block or a later one.
    #[tokio::test]
    async fn a_withdrawal_past_the_largest_balance_fails_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let gwei = word(1_000_000_000);
        for writes in [0, 2] {
            let run = |balance: U256, withdrawals: Vec<Withdrawal>| {
                let mut blocks: Vec<_> = (0..writes)
                    .map(|n| spec(vec![store_call(STORE_CONTRACT, n, 9, false)]))
                    .collect();
                let mut last = with_overrides(
                    spec(vec![]),
                    [(
                        FRESH_ACCOUNT,
                        StateOverride {
                            balance: Some(balance),
                            ..Default::default()
                        },
                    )],
                );
                last.overrides.withdrawals = withdrawals;
                blocks.push(last);
                simulate_every_way(&memory, &inline, &request(&base, blocks, false)).0
            };
            let one_gwei = vec![Withdrawal {
                index: 0,
                validator_index: 1,
                address: address(FRESH_ACCOUNT),
                amount: 1,
            }];
            for balance in [U256::MAX, U256::MAX - gwei + 1] {
                let error = run(balance, one_gwei.clone()).unwrap_err();
                assert!(error.contains("Withdrawal balance overflow"), "{error}");
            }
            let [credited, given] = [run(U256::MAX - gwei, one_gwei), run(U256::MAX, Vec::new())]
                .map(|answer| answer.unwrap().pop().unwrap().block.header.state_root);
            assert_eq!(credited, given);
        }
        assert_untouched(&store, head, &base);
    }

    /// Blocks that do not fit the branch's budget SHALL fail the request also when a later
    /// block, run before their roots were computed, is refused for something else.
    #[tokio::test]
    async fn a_budget_overrun_comes_before_the_errors_of_later_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let (_, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let mut blocks: Vec<_> = (1..6)
            .map(|n| spec(vec![store_call(STORE_CONTRACT, n, n, false)]))
            .collect();
        blocks.push(spec(vec![GenericTransaction {
            from: address(0x77),
            ..plain_call(FRESH_ACCOUNT, 1, Bytes::new(), false)
        }]));
        let request = request(&base, blocks, false);
        let (mut over_budget, mut refused) = (0, 0);
        for budget in (1..=24).map(|step| step * 2 * 1024) {
            let run = |strategy| {
                let answer = inline.simulate_v1_with(request.clone(), strategy, budget);
                answer.unwrap_err()
            };
            let error = run(Strategy::BLOCK_BY_BLOCK);
            assert_eq!(
                format!("{error:?}"),
                format!("{:?}", run(Strategy::FASTEST)),
                "budget {budget}"
            );
            match error {
                SimulationError::ClientLimit(_) => over_budget += 1,
                SimulationError::InvalidTx(_) => refused += 1,
                other => panic!("{other:?}"),
            }
        }
        assert!(over_budget >= 5 && refused >= 5, "{over_budget} {refused}");
        assert_untouched(&store, head, &base);
    }

    /// A slot of the EIP-2935 contract read before it held a hash SHALL not be taken for it
    /// later: here other code, given to the contract by an override and taken back, reads the
    /// slot of a block to come.
    #[tokio::test]
    async fn a_history_slot_read_early_is_read_again_once_it_holds_a_hash() {
        let history = HISTORY_STORAGE_ADDRESS.address;
        let genesis = genesis_with_reader(false, store_history_code());
        let canonical = genesis.alloc[&history].code.clone();
        // Returns SLOAD(calldata[0..32]).
        let slot_reader = &[
            0x60, 0x00, 0x35, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
        ];
        let restored = StateOverride {
            code: Some(synthetic_code(canonical)),
            ..Default::default()
        };
        let write = |n: u64| spec(vec![store_call(STORE_CONTRACT, n, n, false)]);
        let (blocks, stats) = answer_every_way(genesis, |_| {
            vec![
                with_overrides_at(
                    spec(vec![GenericTransaction {
                        to: TxKind::Call(history),
                        ..plain_call(0, 0, block_word(3), false)
                    }]),
                    [(history, code_override(slot_reader))],
                ),
                with_overrides_at(write(2), [(history, restored)]),
                write(3),
                write(4),
                spec(vec![plain_call(HASH_READER, 0, block_word(3), false)]),
            ]
        })
        .await;
        assert_eq!(blocks[0].calls[0].return_data.as_ref(), [0; 32]);
        assert_eq!(
            blocks[4].calls[0].return_data.as_ref(),
            blocks[2].block_hash.as_bytes()
        );
        assert_eq!((stats.blocks_ahead, stats.reruns), (2, 1));
    }

    /// A block run again SHALL still be on top of its own overrides: the roots of the blocks
    /// before it, computed after they were applied, do not bring back the storage they took.
    #[tokio::test]
    async fn a_block_run_again_keeps_what_its_overrides_did() {
        let create = Creation::Create2 { salt: 9 };
        let mut genesis = genesis_with_reader(false, Bytes::from_static(&STORE_BLOCK_HASH));
        genesis.alloc.insert(
            address(FACTORY),
            contract(Bytes::from_static(&CREATE2_FACTORY), &[]),
        );
        let give_storage = storage_override(StorageMode::Diff(slots(&[(1, 1)])));
        let take_storage = storage_override(StorageMode::Replace(slots(&[])));
        let write = |n: u64| store_call(STORE_CONTRACT, n, n, false);
        let look = || plain_call(HASH_READER, 0, block_word(1), false);
        for (last, created) in [(Some(take_storage), true), (None, false)] {
            let (blocks, stats) = answer_every_way(genesis.clone(), |_| {
                vec![
                    spec(vec![write(1)]),
                    with_overrides_at(
                        spec(vec![write(2)]),
                        [(create.target(), give_storage.clone())],
                    ),
                    with_overrides_at(
                        spec(vec![look(), create.call()]),
                        last.map(|override_| (create.target(), override_)),
                    ),
                ]
            })
            .await;
            assert_eq!(create.created(&blocks[2].calls[1]), created);
            assert_eq!((stats.blocks_ahead, stats.reruns), (1, 1));
        }
    }

    /// A linear congruential generator, enough to vary requests and the same on every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % sides
        }
    }

    /// Requests of random blocks SHALL be answered the same every way, on both storages: their
    /// calls write and clear slots, move value, create at addresses that may hold storage,
    /// destroy and re-create contracts, delegate accounts and take it back, look for hashes
    /// both ways, log, revert and run out of gas, under overrides of every kind and with
    /// withdrawals, on the same few accounts and the EIP-2935 contract.
    #[tokio::test]
    async fn random_requests_are_answered_the_same_every_way() {
        let mut ahead = 0;
        let mut reruns = 0;
        for (genesis_index, mut genesis) in
            [pre_cancun_genesis(), l1_genesis(false), l1_genesis(true)]
                .into_iter()
                .enumerate()
        {
            let creations = [
                Creation::Create2 { salt: 1 },
                Creation::Create2 { salt: 2 },
                Creation::Create { creator: 0xc0de },
            ];
            for (at, code, storage) in [
                (
                    DESTRUCTIBLE_CONTRACT,
                    destructible_code(),
                    &[(1, 1), (2, 2)][..],
                ),
                (FACTORY, Bytes::from_static(&CREATE2_FACTORY), &[]),
                (HASH_READER, Bytes::from_static(&STORE_BLOCK_HASH), &[]),
                (HASH_READER + 1, store_history_code(), &[]),
                (LOGGING_CONTRACT, Bytes::from_static(&LOG_VALUE), &[]),
                (REVERTING_CONTRACT, Bytes::from_static(&LOG_AND_REVERT), &[]),
            ] {
                genesis.alloc.insert(address(at), contract(code, storage));
            }
            genesis.alloc.insert(
                creations[0].target(),
                GenesisAccount {
                    nonce: 0,
                    ..contract(Bytes::new(), &[(1, 1)])
                },
            );
            // Before Prague a call cannot delegate anything.
            let delegations = [address(STORE_CONTRACT), Address::zero()].map(delegation_to);
            let delegates = genesis.config.prague_time.is_some();
            let accounts: Vec<Address> = [STORE_CONTRACT, DESTRUCTIBLE_CONTRACT, FRESH_ACCOUNT]
                .map(address)
                .into_iter()
                .chain(creations.map(Creation::target))
                .chain(delegations.iter().map(|(_, signer)| *signer))
                .collect();
            let dir = tempfile::tempdir().unwrap();
            let (memory, inline, store, base) = stores(genesis, dir.path()).await;
            let head = store.inline_merkle_v2_head_block();
            for seed in 0..60u64 {
                let mut dice =
                    Dice((seed * 3 + genesis_index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                let looks_for_hashes = seed % 3 == 0;
                // Most of a request is about one account, for what one block does to it to meet
                // what another does.
                let focus = accounts[dice.roll(accounts.len() as u64) as usize];
                let pick = |dice: &mut Dice| match dice.roll(4) {
                    0 => accounts[dice.roll(accounts.len() as u64) as usize],
                    _ => focus,
                };
                let create = |dice: &mut Dice| {
                    let wanted = pick(dice);
                    let mut creations = creations.iter();
                    let creation = creations.find(|creation| creation.target() == wanted);
                    creation.unwrap_or(&Creation::Create2 { salt: 1 }).call()
                };
                let blocks: Vec<_> = (0..2 + dice.roll(6))
                    .map(|number| {
                        let calls = (0..dice.roll(5))
                            .map(|_| {
                                let at = pick(&mut dice);
                                let to_low = |at, value, input| plain_call(at, value, input, false);
                                let kind = dice.roll(12);
                                if looks_for_hashes && kind >= 9 {
                                    let block = block_word(dice.roll(number + 2));
                                    return to_low(HASH_READER + dice.roll(2), 0, block);
                                }
                                if delegates && dice.roll(8) == 0 {
                                    let (delegation, _) = &delegations[dice.roll(2) as usize];
                                    return GenericTransaction {
                                        authorization_list: Some(vec![delegation.into()]),
                                        ..to_low(FRESH_ACCOUNT, dice.roll(2), Bytes::new())
                                    };
                                }
                                match kind {
                                    0..=3 => {
                                        store_call_at(at, 1 + dice.roll(3), dice.roll(2), false)
                                    }
                                    4 => to_low(DESTRUCTIBLE_CONTRACT, 0, Bytes::new()),
                                    5 | 6 => create(&mut dice),
                                    7 => to_low(LOGGING_CONTRACT, dice.roll(3), Bytes::new()),
                                    8 => to_low(REVERTING_CONTRACT, 0, Bytes::new()),
                                    9 => GenericTransaction {
                                        gas: Some(22_000),
                                        ..store_call(STORE_CONTRACT, 7, 7, false)
                                    },
                                    _ => GenericTransaction {
                                        to: TxKind::Call(at),
                                        ..to_low(0, dice.roll(2), Bytes::new())
                                    },
                                }
                            })
                            .collect();
                        let mut overrides: BTreeMap<Address, StateOverride> = BTreeMap::new();
                        for _ in 0..dice.roll(3) {
                            let at = pick(&mut dice);
                            let some_slots: Vec<(u64, u64)> = (0..dice.roll(3))
                                .map(|_| (1 + dice.roll(3), dice.roll(2)))
                                .collect();
                            let override_ = match dice.roll(6) {
                                0 => storage_override(StorageMode::Replace(slots(&some_slots))),
                                1 | 2 => storage_override(StorageMode::Diff(slots(&some_slots))),
                                3 => code_override(&STORE_AND_LOG),
                                4 => code_override(&[]),
                                _ => StateOverride {
                                    balance: Some(word(dice.roll(2) * 1_000)),
                                    nonce: Some(dice.roll(2)),
                                    ..Default::default()
                                },
                            };
                            overrides.insert(at, override_);
                        }
                        let mut block = with_overrides_at(spec(calls), overrides);
                        if dice.roll(4) == 0 {
                            let history = HISTORY_STORAGE_ADDRESS.address;
                            block.overrides.withdrawals = [history, accounts[0]]
                                .map(|address| Withdrawal {
                                    index: number,
                                    validator_index: 0,
                                    address,
                                    amount: 1 + dice.roll(2),
                                })
                                .into();
                        }
                        block
                    })
                    .collect();
                let request = SimulationRequest {
                    trace_transfers: dice.roll(2) == 0,
                    ..request(&base, blocks, false)
                };
                let (_, stats) = simulate_every_way(&memory, &inline, &request);
                ahead += stats.blocks_ahead;
                reruns += stats.reruns;
            }
            assert_untouched(&store, head, &base);
        }
        assert!(ahead > 200 && reruns > 10, "{ahead} ahead, {reruns} reruns");
    }

    /// A contract destroyed in one block and re-created by an override two blocks later SHALL
    /// come back without any of its old storage, through a block that changes nothing, with
    /// the same roots as the tries give.
    #[tokio::test]
    async fn destroyed_and_recreated_contract_roots_match_the_tries() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(pre_cancun_genesis(), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let (code_hash, code) = synthetic_code(destructible_code());
        let blocks = vec![
            spec(vec![plain_call(
                DESTRUCTIBLE_CONTRACT,
                0,
                Bytes::new(),
                false,
            )]),
            spec(vec![]),
            with_overrides(
                spec(vec![store_call(DESTRUCTIBLE_CONTRACT, 3, 3, false)]),
                [(
                    DESTRUCTIBLE_CONTRACT,
                    StateOverride {
                        code: Some((code_hash, code)),
                        balance: Some(word(1)),
                        ..Default::default()
                    },
                )],
            ),
            spec(vec![store_call(DESTRUCTIBLE_CONTRACT, 1, 7, false)]),
            spec(vec![plain_call(
                DESTRUCTIBLE_CONTRACT,
                0,
                Bytes::new(),
                false,
            )]),
        ];
        let request = request(&base, blocks, false);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        for (index, block) in simulated.iter().enumerate() {
            assert!(
                block.calls.iter().all(|call| call.success),
                "block {index}: {:?}",
                block.calls
            );
        }
        let roots: Vec<H256> = simulated
            .iter()
            .map(|block| block.block.header.state_root)
            .collect();
        assert_ne!(roots[0], base.state_root, "the destruction changes state");
        assert_eq!(roots[1], roots[0], "a block without calls changes nothing");
        assert_ne!(roots[2], roots[1], "the re-creation changes state");
        assert_untouched(&store, head, &base);
    }

    /// A full window of `MAX_SIMULATE_BLOCKS` blocks, each writing the beacon-root and
    /// block-hash history contracts, SHALL fit the branch's overlay budget.
    #[tokio::test]
    async fn a_full_window_of_blocks_fits_the_branch_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let mut last = spec(vec![store_call(STORE_CONTRACT, 9, 9, false)]);
        last.overrides.number = Some(base.number + MAX_SIMULATE_BLOCKS);
        let expected = memory
            .simulate_v1(request(&base, vec![last.clone()], false))
            .unwrap();
        let simulated = inline
            .simulate_v1(request(&base, vec![last], false))
            .unwrap();
        assert_eq!(simulated.len(), MAX_SIMULATE_BLOCKS as usize);
        assert_same_blocks(&expected, &simulated);
        assert_untouched(&store, head, &base);
    }

    /// A request whose changes outgrow the overlay budget SHALL fail with a client limit, on a
    /// branch and on tries, refused before either builds anything since the rows alone are too
    /// many, and one cancelled before it starts SHALL stop, both leaving the canonical state
    /// untouched.
    #[tokio::test]
    async fn an_oversized_or_cancelled_simulation_fails_without_touching_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();

        let replacement: BTreeMap<H256, U256> = (1..=450_000u64)
            .map(|slot| (H256::from_low_u64_be(slot), word(slot)))
            .collect();
        let oversized = with_overrides(
            spec(vec![]),
            [(
                STORE_CONTRACT,
                StateOverride {
                    storage_mode: StorageMode::Replace(replacement),
                    ..Default::default()
                },
            )],
        );
        for blockchain in [&memory, &inline] {
            let err = blockchain
                .simulate_v1(request(&base, vec![oversized.clone()], false))
                .unwrap_err();
            assert!(
                matches!(&err, SimulationError::ClientLimit(message) if message.contains("overlay")),
                "{err:?}"
            );
        }
        assert_untouched(&store, head, &base);

        let cancelled = Arc::new(AtomicBool::new(true));
        let mut cancelled_request = request(&base, mutating_chain(&base, false), false);
        cancelled_request.cancelled = Some(cancelled);
        let err = inline.simulate_v1(cancelled_request).unwrap_err();
        assert!(
            matches!(&err, SimulationError::Internal(message) if message.contains("timeout")),
            "{err:?}"
        );
        assert_untouched(&store, head, &base);
    }

    /// The output of all the calls of a request together, whether they return or revert it and in
    /// one block or several, SHALL not take more than [`SIMULATION_RESULT_BYTES`].
    #[tokio::test]
    async fn results_past_their_budget_fail_the_request() {
        const MIB: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let (memory, _, _, base) = stores(l1_genesis(false), dir.path()).await;
        for exit in [0xf3, 0xfd] {
            // RETURN or REVERT with the first MiB of memory.
            let code = Code::from_bytecode(
                Bytes::from(vec![0x62, 0x10, 0x00, 0x00, 0x60, 0x00, exit]),
                &NativeCrypto,
            );
            let run = |blocks: usize, calls: usize| {
                let mut call = store_call(STORE_CONTRACT, 0, 0, false);
                call.gas = Some(3_000_000);
                let mut block = with_overrides(
                    spec(vec![call; calls]),
                    [(
                        STORE_CONTRACT,
                        StateOverride {
                            code: Some((code.hash, code.clone())),
                            ..Default::default()
                        },
                    )],
                );
                block.overrides.gas_limit = Some(1_000_000_000);
                memory.simulate_v1(request(&base, vec![block; blocks], false))
            };
            assert_eq!(run(2, 1).unwrap().len(), 2);
            let calls = SIMULATION_RESULT_BYTES / MIB / 4 + 1;
            let err = run(4, calls).unwrap_err();
            assert!(
                matches!(&err, SimulationError::ClientLimit(message) if message.contains("results")),
                "{err:?}"
            );
        }
    }

    /// Tells `reached` when the first span named `name` opens on a thread it is the default
    /// subscriber of; records nothing.
    struct SpanProbe {
        name: &'static str,
        reached: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl tracing::Subscriber for SpanProbe {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.is_span()
        }

        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            if span.metadata().name() == self.name
                && let Some(reached) = self.reached.lock().unwrap().take()
            {
                let _ = reached.send(());
            }
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, _: &tracing::Event<'_>) {}

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A simulation cancelled while a call runs SHALL stop inside that call, rather than run
    /// it to the end of its gas, and leave the canonical state untouched. The flag is set once
    /// the call has read storage, past every check the simulation makes between calls, so only
    /// the interpreter can see it.
    #[tokio::test]
    async fn a_simulation_cancelled_during_a_call_stops_inside_it() {
        /// `PUSH1 0 SLOAD POP`, then `JUMPDEST PUSH1 4 JUMP`: reads slot 0 once, then loops
        /// until the gas runs out, 12 gas an iteration.
        const READ_THEN_LOOP: [u8; 8] = [0x60, 0x00, 0x54, 0x50, 0x5b, 0x60, 0x04, 0x56];
        const LOOP_CONTRACT: u64 = 0x5700;
        let mut genesis = pre_cancun_genesis();
        genesis.alloc.insert(
            address(LOOP_CONTRACT),
            contract(Bytes::from_static(&READ_THEN_LOOP), &[(0, 1)]),
        );
        let dir = tempfile::tempdir().unwrap();
        let (_, inline, store, base) = stores(genesis, dir.path()).await;
        let head = store.inline_merkle_v2_head_block();

        // Tens of billions of iterations: minutes of work unless the interpreter checks the
        // flag.
        let gas = 1u64 << 40;
        let mut looping = spec(vec![GenericTransaction {
            gas: Some(gas),
            ..plain_call(LOOP_CONTRACT, 0, Bytes::new(), false)
        }]);
        looping.overrides.gas_limit = Some(gas);
        let cancelled = Arc::new(AtomicBool::new(false));
        /// Cancels the simulation when dropped, so that it stops even if the test fails
        /// before cancelling it, rather than loop on after the test.
        struct CancelGuard(Arc<AtomicBool>);
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _cancel_on_exit = CancelGuard(cancelled.clone());
        let mut looping_request = request(&base, vec![looping], false);
        looping_request.cancelled = Some(cancelled.clone());

        // Registered for the whole test so that the probe is not the only scoped dispatcher:
        // with just one, tracing caches a span's interest from the default dispatcher of
        // whichever thread reaches the span first, which may be a test running alongside, and
        // the probe would then never see it. With two, the interest combines both.
        let _second_dispatcher =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (reached, read) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // No state override, and no system call before Cancun: the first storage read is
            // the call's `SLOAD`, in `StoreVmDatabase::get_storage_slot`'s span.
            let probe = SpanProbe {
                name: "Storage read",
                reached: std::sync::Mutex::new(Some(reached)),
            };
            let result =
                tracing::subscriber::with_default(probe, || inline.simulate_v1(looping_request));
            let _ = done.send(result);
        });
        read.recv_timeout(std::time::Duration::from_secs(30))
            .expect("the call must read its slot before the cancellation");
        cancelled.store(true, Ordering::Relaxed);
        let err = finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the call must stop soon after the cancellation")
            .unwrap_err();
        assert!(
            matches!(&err, SimulationError::Internal(message) if message.contains("timeout")),
            "{err:?}"
        );
        assert_untouched(&store, head, &base);
    }

    /// The root the commit path gives `simulated`, the first block simulated on `base`: its
    /// calls executed again by LEVM on the base state under the same header, with the same
    /// system calls and requests, and the state transitions LEVM emits applied as a block
    /// commit applies them. Returns those transitions too.
    fn canonical_root(
        blockchain: &Blockchain,
        base: &BlockHeader,
        simulated: &SimulatedBlock,
    ) -> (H256, Vec<AccountUpdate>) {
        let store = &blockchain.storage;
        let header = &simulated.block.header;
        let db = StoreVmDatabase::new(store.clone(), base.clone()).unwrap();
        let mut evm = blockchain.new_evm(db).unwrap();
        evm.apply_system_calls(header).unwrap();
        let config = SimTxConfig {
            validate: false,
            trace_transfers: false,
        };
        let mut gas_spent = 0;
        for (tx, sender) in simulated
            .block
            .body
            .transactions
            .iter()
            .zip(&simulated.senders)
        {
            evm.execute_tx_simulate(tx, header, &mut gas_spent, *sender, &config)
                .unwrap();
        }
        if store
            .get_chain_config()
            .is_prague_activated(header.timestamp)
        {
            evm.extract_requests(&simulated.receipts, header).unwrap();
        }
        let transitions = evm.get_state_transitions().unwrap();
        let root = store
            .preview_account_updates_state_root(base.hash(), &transitions)
            .unwrap()
            .unwrap();
        (root, transitions)
    }

    /// A pre-Cancun `SELFDESTRUCT` SHALL delete the contract: LEVM emits the deletion along
    /// with the emptied account's info, and the simulated root SHALL be the one the commit
    /// path gives LEVM's own transitions, on both storages.
    #[tokio::test]
    async fn a_pre_cancun_selfdestruct_root_matches_the_committed_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(pre_cancun_genesis(), dir.path()).await;
        let blocks = vec![spec(vec![plain_call(
            DESTRUCTIBLE_CONTRACT,
            0,
            Bytes::new(),
            false,
        )])];
        let request = request(&base, blocks, false);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        assert!(simulated[0].calls[0].success);
        for blockchain in [&memory, &inline] {
            let (root, transitions) = canonical_root(blockchain, &base, &simulated[0]);
            assert!(
                transitions
                    .iter()
                    .any(|update| update.address == address(DESTRUCTIBLE_CONTRACT)
                        && update.removed
                        && update.info.is_some()),
                "{transitions:?}"
            );
            assert_eq!(simulated[0].block.header.state_root, root);
        }
    }

    /// From Cancun on (EIP-6780), a `SELFDESTRUCT` SHALL keep a contract that existed before
    /// the call, code and storage, and SHALL delete one created in the same call; the
    /// simulated root SHALL be the one the commit path gives LEVM's own transitions.
    #[tokio::test]
    async fn a_cancun_selfdestruct_keeps_an_existing_contract_and_deletes_a_new_one() {
        let mut genesis = l1_genesis(false);
        genesis.alloc.insert(
            address(DESTRUCTIBLE_CONTRACT),
            contract(destructible_code(), &[(1, 1), (2, 2)]),
        );
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(genesis, dir.path()).await;
        let create_and_destroy = GenericTransaction {
            from: address(SENDER),
            to: TxKind::Create,
            gas: Some(200_000),
            // `CALLER SELFDESTRUCT` as the init code.
            input: Bytes::from_static(&[0x33, 0xff]),
            ..Default::default()
        };
        let blocks = vec![
            spec(vec![
                plain_call(DESTRUCTIBLE_CONTRACT, 0, Bytes::new(), false),
                create_and_destroy,
            ]),
            spec(vec![store_call(DESTRUCTIBLE_CONTRACT, 3, 3, false)]),
        ];
        let request = request(&base, blocks, false);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        for (index, block) in simulated.iter().enumerate() {
            assert!(
                block.calls.iter().all(|call| call.success),
                "block {index}: {:?}",
                block.calls
            );
        }
        assert_eq!(
            simulated[1].calls[0].logs.len(),
            1,
            "the destroyed contract keeps its code"
        );
        let created = ethrex_common::evm::calculate_create_address(address(SENDER), 1);
        for blockchain in [&memory, &inline] {
            let (root, transitions) = canonical_root(blockchain, &base, &simulated[0]);
            assert!(
                transitions.iter().all(|update| !update.removed
                    && update.address != created
                    && (update.address != address(DESTRUCTIBLE_CONTRACT)
                        || !update.removed_storage)),
                "{transitions:?}"
            );
            assert_eq!(simulated[0].block.header.state_root, root);
        }
    }

    /// A state override that only moves a precompile SHALL write no state: a block without
    /// calls on a fork without state-changing system calls keeps the base root.
    #[tokio::test]
    async fn a_move_only_override_writes_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, _, base) = stores(pre_cancun_genesis(), dir.path()).await;
        let blocks = vec![with_overrides(
            spec(vec![]),
            [(
                1,
                StateOverride {
                    move_precompile_to: Some(address(RELOCATED_ECRECOVER)),
                    ..Default::default()
                },
            )],
        )];
        let request = request(&base, blocks, false);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        assert_eq!(simulated[0].block.header.state_root, base.state_root);
    }

    /// An empty `stateDiff` SHALL write nothing: on an absent account in a block that changes
    /// nothing else, no account appears and the block keeps the base root. It is neither
    /// materialized nor one that might empty the storage, the two conditions under which an
    /// override takes a branch layer, so the branch takes none. An empty `state` still wipes
    /// the storage.
    #[tokio::test]
    async fn an_empty_state_diff_writes_no_state() {
        let empty_diff = StateOverride {
            storage_mode: StorageMode::Diff(BTreeMap::new()),
            ..Default::default()
        };
        assert!(!empty_diff.has_state_write());
        assert!(!empty_diff.writes_storage());
        assert!(!empty_diff.might_empty_storage());
        assert!(
            StateOverride {
                storage_mode: StorageMode::Replace(BTreeMap::new()),
                ..Default::default()
            }
            .writes_storage()
        );

        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(pre_cancun_genesis(), dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let blocks = vec![with_overrides(spec(vec![]), [(FRESH_ACCOUNT, empty_diff)])];
        let request = request(&base, blocks, false);
        let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
        assert_eq!(simulated[0].block.header.state_root, base.state_root);
        assert_untouched(&store, head, &base);
    }

    /// Deploys the init code `STOP` with `CREATE2` under the salt `calldata[0..32]`, and
    /// returns the created address as a word, zero when the creation fails.
    const CREATE2_FACTORY: [u8; 18] = [
        0x60, 0x00, 0x35, // PUSH1 0x00 CALLDATALOAD (salt)
        0x60, 0x01, // PUSH1 0x01 (size)
        0x60, 0x00, // PUSH1 0x00 (offset)
        0x60, 0x00, // PUSH1 0x00 (value)
        0xf5, // CREATE2
        0x60, 0x00, 0x52, // PUSH1 0x00 MSTORE
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 0x20 PUSH1 0x00 RETURN
    ];
    const FACTORY: u64 = 0x5600;
    const FIRST_CREATOR: u64 = 0xc000;
    /// The init code both kinds of creation deploy: `STOP`.
    const STOP_INIT_CODE: [u8; 1] = [0x00];

    /// How a collision case creates its contract.
    #[derive(Clone, Copy, Debug)]
    enum Creation {
        /// A creating call from `creator`, a sender at nonce zero.
        Create { creator: u64 },
        /// `CREATE2` from [`FACTORY`] under `salt`.
        Create2 { salt: u64 },
    }

    impl Creation {
        fn target(self) -> Address {
            match self {
                Self::Create { creator } => {
                    ethrex_common::evm::calculate_create_address(address(creator), 0)
                }
                Self::Create2 { salt } => ethrex_levm::utils::calculate_create2_address(
                    address(FACTORY),
                    &STOP_INIT_CODE,
                    word(salt),
                )
                .unwrap(),
            }
        }

        fn call(self) -> GenericTransaction {
            match self {
                Self::Create { creator } => GenericTransaction {
                    from: address(creator),
                    to: TxKind::Create,
                    gas: Some(200_000),
                    input: Bytes::from_static(&STOP_INIT_CODE),
                    ..Default::default()
                },
                Self::Create2 { salt } => plain_call(
                    FACTORY,
                    0,
                    Bytes::copy_from_slice(H256::from_low_u64_be(salt).as_bytes()),
                    false,
                ),
            }
        }

        /// Whether `result`, the creating call's, created the contract at [`Self::target`].
        fn created(self, result: &SimulatedCallResult) -> bool {
            match self {
                Self::Create { .. } => result.success,
                Self::Create2 { .. } => {
                    assert!(result.success, "{result:?}");
                    let target = H256::from(self.target());
                    let returned = H256::from_slice(&result.return_data);
                    assert!(returned == target || returned.is_zero(), "{returned:?}");
                    returned == target
                }
            }
        }
    }

    /// One EIP-7610 collision case: the storage the target holds in the base state, the
    /// blocks leading to the creation, given the target and the creating call, and whether
    /// the creation collides.
    struct CollisionCase {
        name: &'static str,
        base_storage: &'static [(u64, u64)],
        blocks: fn(Address, GenericTransaction) -> Vec<SimulationBlockSpec>,
        collides: bool,
    }

    fn storage_override(storage_mode: StorageMode) -> StateOverride {
        StateOverride {
            storage_mode,
            ..Default::default()
        }
    }

    fn code_override(code: &'static [u8]) -> StateOverride {
        StateOverride {
            code: Some(synthetic_code(Bytes::from_static(code))),
            ..Default::default()
        }
    }

    fn slots(entries: &[(u64, u64)]) -> BTreeMap<H256, U256> {
        entries
            .iter()
            .map(|(key, value)| (H256::from_low_u64_be(*key), word(*value)))
            .collect()
    }

    /// A call writing `value` to `slot` of `target`, an account without code or nonce, run
    /// as [`STORE_AND_LOG`] code an override gives it for that block; the next block takes the
    /// code away again, leaving the account with nothing but what the call left in storage.
    fn call_writes(target: Address, slot: u64, value: u64) -> [SimulationBlockSpec; 2] {
        [
            with_overrides_at(
                spec(vec![store_call_at(target, slot, value, false)]),
                [(target, code_override(&STORE_AND_LOG))],
            ),
            with_overrides_at(spec(vec![]), [(target, code_override(&[]))]),
        ]
    }

    fn collision_cases() -> Vec<CollisionCase> {
        vec![
            CollisionCase {
                name: "an override writes a slot of an absent account in the same block",
                base_storage: &[],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Diff(slots(&[(1, 1)]))),
                        )],
                    )]
                },
                collides: true,
            },
            CollisionCase {
                name: "an override writes a slot of an absent account a block before",
                base_storage: &[],
                blocks: |target, create| {
                    vec![
                        with_overrides_at(
                            spec(vec![]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(1, 1)]))),
                            )],
                        ),
                        spec(vec![create]),
                    ]
                },
                collides: true,
            },
            CollisionCase {
                name: "a call writes a slot of an absent account blocks before",
                base_storage: &[],
                blocks: |target, create| {
                    let mut blocks = call_writes(target, 1, 1).to_vec();
                    blocks.push(spec(vec![create]));
                    blocks
                },
                collides: true,
            },
            CollisionCase {
                name: "a replacing override empties the storage",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(target, storage_override(StorageMode::Replace(slots(&[]))))],
                    )]
                },
                collides: false,
            },
            CollisionCase {
                name: "an override zeroes the last slot",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Diff(slots(&[(1, 0)]))),
                        )],
                    )]
                },
                collides: false,
            },
            CollisionCase {
                name: "a call zeroes the last slot blocks before",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    let mut blocks = call_writes(target, 1, 0).to_vec();
                    blocks.push(spec(vec![create]));
                    blocks
                },
                collides: false,
            },
            CollisionCase {
                name: "a replacing override empties the storage a block before",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![
                        with_overrides_at(
                            spec(vec![]),
                            [(target, storage_override(StorageMode::Replace(slots(&[]))))],
                        ),
                        spec(vec![create]),
                    ]
                },
                collides: false,
            },
            CollisionCase {
                name: "a replacing override empties storage an override gave a block before",
                base_storage: &[],
                blocks: |target, create| {
                    vec![
                        with_overrides_at(
                            spec(vec![]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(1, 1)]))),
                            )],
                        ),
                        with_overrides_at(
                            spec(vec![create]),
                            [(target, storage_override(StorageMode::Replace(slots(&[]))))],
                        ),
                    ]
                },
                collides: false,
            },
            CollisionCase {
                name: "a replacing override empties storage a call gave blocks before",
                base_storage: &[],
                blocks: |target, create| {
                    let mut blocks = call_writes(target, 1, 1).to_vec();
                    blocks.push(with_overrides_at(
                        spec(vec![create]),
                        [(target, storage_override(StorageMode::Replace(slots(&[]))))],
                    ));
                    blocks
                },
                collides: false,
            },
            CollisionCase {
                name: "a replacing override sets only zero slots",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Replace(slots(&[(1, 0), (2, 0)]))),
                        )],
                    )]
                },
                collides: false,
            },
            CollisionCase {
                name: "a replacing override sets another slot",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Replace(slots(&[(2, 1)]))),
                        )],
                    )]
                },
                collides: true,
            },
            CollisionCase {
                name: "a call zeroes the only slot a replacing override left",
                base_storage: &[(2, 2)],
                blocks: |target, create| {
                    let mut blocks = call_writes(target, 1, 0).to_vec();
                    for override_ in blocks[0].state_overrides.values_mut() {
                        override_.storage_mode = StorageMode::Replace(slots(&[(1, 1)]));
                    }
                    blocks.push(spec(vec![create]));
                    blocks
                },
                collides: false,
            },
            CollisionCase {
                name: "an override zeroes the slot an override gave a block before",
                base_storage: &[],
                blocks: |target, create| {
                    vec![
                        with_overrides_at(
                            spec(vec![]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(1, 1)]))),
                            )],
                        ),
                        with_overrides_at(
                            spec(vec![create]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(1, 0)]))),
                            )],
                        ),
                    ]
                },
                collides: false,
            },
            CollisionCase {
                name: "an override writes a slot after another override emptied the storage",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![
                        with_overrides_at(
                            spec(vec![]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(1, 0)]))),
                            )],
                        ),
                        with_overrides_at(
                            spec(vec![create]),
                            [(
                                target,
                                storage_override(StorageMode::Diff(slots(&[(2, 1)]))),
                            )],
                        ),
                    ]
                },
                collides: true,
            },
            CollisionCase {
                name: "an override adds a slot to the storage",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Diff(slots(&[(2, 1)]))),
                        )],
                    )]
                },
                collides: true,
            },
            CollisionCase {
                name: "an override zeroes the last slot and writes another",
                base_storage: &[(1, 1)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Diff(slots(&[(1, 0), (2, 1)]))),
                        )],
                    )]
                },
                collides: true,
            },
            CollisionCase {
                name: "an override zeroes one of two slots",
                base_storage: &[(1, 1), (2, 2)],
                blocks: |target, create| {
                    vec![with_overrides_at(
                        spec(vec![create]),
                        [(
                            target,
                            storage_override(StorageMode::Diff(slots(&[(1, 0)]))),
                        )],
                    )]
                },
                collides: true,
            },
        ]
    }

    /// A `CREATE` or `CREATE2` at an address with neither code nor nonce SHALL collide
    /// (EIP-7610) exactly when that address holds storage at the simulated state: storage an
    /// override or an earlier call gave it, and not storage an override or an earlier call
    /// took away. Both storages SHALL agree on every block.
    #[tokio::test]
    async fn create_collisions_follow_the_simulated_storage() {
        let cases = collision_cases();
        let creations = |index: usize| {
            [
                Creation::Create {
                    creator: FIRST_CREATOR + index as u64,
                },
                Creation::Create2 { salt: index as u64 },
            ]
        };
        let mut genesis = l1_genesis(false);
        genesis.alloc.insert(
            address(FACTORY),
            contract(Bytes::from_static(&CREATE2_FACTORY), &[]),
        );
        for (index, case) in cases.iter().enumerate() {
            if case.base_storage.is_empty() {
                continue;
            }
            for creation in creations(index) {
                genesis.alloc.insert(
                    creation.target(),
                    GenesisAccount {
                        nonce: 0,
                        ..contract(Bytes::new(), case.base_storage)
                    },
                );
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (memory, inline, store, base) = stores(genesis, dir.path()).await;
        let head = store.inline_merkle_v2_head_block();
        let mut wrong = Vec::new();
        for (index, case) in cases.iter().enumerate() {
            for creation in creations(index) {
                let blocks = (case.blocks)(creation.target(), creation.call());
                let request = request(&base, blocks, false);
                let simulated = simulate_every_way(&memory, &inline, &request).0.unwrap();
                let (last, earlier) = simulated.split_last().unwrap();
                for block in earlier {
                    assert!(
                        block.calls.iter().all(|call| call.success),
                        "{}: {creation:?}: {:?}",
                        case.name,
                        block.calls
                    );
                }
                if creation.created(last.calls.last().unwrap()) == case.collides {
                    wrong.push((case.name, creation));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "created on a collision, or collided on empty storage: {wrong:#?}"
        );
        assert_untouched(&store, head, &base);
    }
}
