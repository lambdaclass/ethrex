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
    types::{
        AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, ChainConfig, EIP1559Transaction,
        EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, ELASTICITY_MULTIPLIER, Fork,
        GenericTransaction, LegacyTransaction, Log, Receipt, Transaction, TxKind, Withdrawal,
        bloom_from_logs, calc_excess_blob_gas, calculate_base_fee_per_gas, compute_receipts_root,
        compute_transactions_root, compute_withdrawals_root, requests::compute_requests_hash,
        tx_fields::AuthorizationTuple,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    StateView, Store, api::InlineMerkleV2PreviewBranch, error::StoreError, hash_address, hash_key,
};
use ethrex_trie::Trie;
use ethrex_vm::{
    SimTxConfig, SimulationTxError, TRACE_TRANSFER_ADDRESS, TxResult, TxValidationError,
    backends::levm::{get_max_allowed_gas_limit, validate_blob_hash_list},
};
use thiserror::Error;

use crate::{
    Blockchain, BlockchainType,
    vm::{
        SimulationOverlay, SimulationVmDatabase, StateOverride, StorageMode, StoreVmDatabase,
        precompile_moves,
    },
};

/// Maximum simulated block height above the base block (geth's
/// `maxSimulateBlocks`). Also the `BLOCKHASH` window, so every simulated block
/// can resolve every other one.
pub const MAX_SIMULATE_BLOCKS: u64 = 256;
/// Timestamp increment for blocks without an explicit `time` override.
const SIMULATED_BLOCK_TIME: u64 = 12;
/// Most bytes the private overlays of one simulation's inline-Merkle branch may take (see
/// [`ethrex_storage::Store::begin_flat_v2_preview_branch`]), so that a request cannot grow
/// the node's memory without bound; a request past it fails.
const SIMULATION_BRANCH_OVERLAY_BYTES: usize = 64 * 1024 * 1024;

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

/// Build a simulated block header from its (possibly simulated) parent.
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
        parent_hash: parent.hash(),
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: overrides.coinbase.unwrap_or(parent.coinbase),
        // state/transactions/receipts roots, bloom and gas_used are filled in
        // after execution.
        state_root: parent.state_root,
        transactions_root: compute_transactions_root(&[], &NativeCrypto),
        receipts_root: compute_receipts_root(&[], &NativeCrypto),
        difficulty: overrides.difficulty.unwrap_or_default(),
        number,
        gas_limit,
        gas_used: 0,
        timestamp,
        prev_randao: overrides.prev_randao.unwrap_or_default(),
        nonce: 0,
        base_fee_per_gas,
        withdrawals_root: chain_config
            .is_shanghai_activated(timestamp)
            .then(|| compute_withdrawals_root(&overrides.withdrawals, &NativeCrypto)),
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
    override_: StateOverride,
    pre_db: &SimulationVmDatabase<StoreVmDatabase>,
) -> Result<AccountUpdate, SimulationError> {
    use ethrex_vm::VmDatabase;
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
    update.code = override_.code.map(|(_, code)| code);
    match override_.storage_mode {
        StorageMode::None => {}
        StorageMode::Replace(map) => {
            update.removed_storage = true;
            update.added_storage = map.into_iter().collect();
        }
        StorageMode::Diff(map) => {
            update.added_storage = map.into_iter().collect();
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

/// The accounts one simulated block changed, merged into the overlay as they come.
#[derive(Debug, Default)]
struct BlockChanges(BTreeMap<Address, TouchedAccount>);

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

    /// The block's changes as updates of its parent's state, for roots computed one block at a
    /// time: each account the block changed at its final state in `overlay`, its storage
    /// cleared only if this block cleared it, and the slots this block wrote since, at their
    /// final values (zero deleting them). A clear from an earlier block is already part of the
    /// parent's state; repeating it would erase the slots written after it.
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
}

impl SimulatedStateRoots {
    /// The tries of state `base_root`, or `None` when the node does not hold it.
    fn open(store: &Store, base_root: H256) -> Result<Option<Self>, SimulationError> {
        let Some(base) = store.state_view(base_root).map_err(internal)? else {
            return Ok(None);
        };
        Self::over(Arc::new(base)).map(Some)
    }

    /// The tries of the state `base` reads.
    fn over(base: Arc<StateView>) -> Result<Self, SimulationError> {
        let state_trie = base.open_working_state_trie().map_err(internal)?;
        Ok(Self {
            base,
            state_trie,
            storage_tries: Default::default(),
        })
    }

    /// The root after applying `changes`, one block's, whose cumulative result `overlay`
    /// already holds; `parent_root` when the block changed nothing. Records in `overlay` the
    /// storage root each account the block changed ends with.
    fn apply(
        &mut self,
        overlay: &mut SimulationOverlay,
        changes: BlockChanges,
        parent_root: H256,
    ) -> Result<H256, SimulationError> {
        if changes.0.is_empty() {
            return Ok(parent_root);
        }
        let mut storage_roots = Vec::with_capacity(changes.0.len());
        for (address, touched) in changes.0 {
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
        }
        for (address, storage_root) in storage_roots {
            overlay.record_storage_root(address, storage_root);
        }
        Ok(self.state_trie.hash_no_commit_sequential(&NativeCrypto))
    }
}

/// Where a simulation's state roots come from, one root step at a time: each block's, and,
/// ahead of it, one for its state overrides when they write storage.
enum StateRootSource {
    /// The base state's tries, changed in memory step by step.
    Tries(SimulatedStateRoots),
    /// On inline-Merkle storage, a private branch of the base block taking each step's own
    /// changes (see [`BlockChanges::block_updates`]), pinning the base state for the whole
    /// chain.
    Branch(Box<dyn InlineMerkleV2PreviewBranch>),
    /// The cumulative changes applied to the base block's trie, when no snapshot of the base
    /// state opens. Records no storage roots, so reads fall back to the conservative ones.
    Cumulative { base_hash: H256 },
    /// Inline-Merkle storage that does not hold the base block: only a step that changes
    /// nothing has a root.
    Unavailable,
}

impl StateRootSource {
    /// Fails with a client limit when state overrides changing `accounts` accounts and writing
    /// `slots` storage slots cannot fit what is left of the branch's overlay budget, checked
    /// before their updates are built; the other sources keep no budget.
    fn ensure_overrides_fit(&self, accounts: usize, slots: usize) -> Result<(), SimulationError> {
        match self {
            Self::Branch(branch) => branch.ensure_rows_fit(accounts, slots).map_err(store_error),
            Self::Tries(_) | Self::Cumulative { .. } | Self::Unavailable => Ok(()),
        }
    }

    /// The root after `changes`, whose cumulative result `overlay` already holds, applied on
    /// top of `parent_root`; records in `overlay` the storage root each account they changed
    /// ends with, except from [`Self::Cumulative`].
    fn apply(
        &mut self,
        store: &Store,
        overlay: &mut SimulationOverlay,
        changes: BlockChanges,
        parent_root: H256,
    ) -> Result<H256, SimulationError> {
        if changes.0.is_empty() {
            return Ok(parent_root);
        }
        match self {
            Self::Tries(tries) => tries.apply(overlay, changes, parent_root),
            Self::Branch(branch) => {
                let root = branch
                    .apply_block(&changes.block_updates(overlay))
                    .map_err(store_error)?;
                for address in changes.0.keys() {
                    let storage_root = branch
                        .account_storage_root(*address)
                        .map_err(store_error)?
                        .unwrap_or(*EMPTY_TRIE_HASH);
                    overlay.record_storage_root(*address, storage_root);
                }
                Ok(root)
            }
            Self::Cumulative { base_hash } => Ok(store
                .apply_account_updates_batch(*base_hash, &overlay.updates_vec())
                .map_err(store_error)?
                .ok_or_else(|| SimulationError::Internal("base block state not found".to_string()))?
                .state_trie_hash),
            Self::Unavailable => Err(SimulationError::Internal(
                "base block state not found".to_string(),
            )),
        }
    }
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

impl Blockchain {
    /// Execute an `eth_simulateV1` request: simulate a chain of blocks on top
    /// of `request.base`, chaining state across blocks, without committing
    /// anything to the store.
    pub fn simulate_v1(
        &self,
        request: SimulationRequest,
    ) -> Result<Vec<SimulatedBlock>, SimulationError> {
        let base = request.base;
        let base_hash = base.hash();
        let chain_config = self.storage.get_chain_config();
        let is_l1 = matches!(self.options.r#type, BlockchainType::L1);
        let sim_config = SimTxConfig {
            validate: request.validation,
            trace_transfers: request.trace_transfers,
        };

        let blocks = sanitize_blocks(&base, request.blocks)?;

        let cancelled = request.cancelled;
        let is_cancelled = || {
            cancelled
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        };
        let timed_out = || SimulationError::Internal("eth_simulateV1 timeout".to_string());
        let check_cancelled = || -> Result<(), SimulationError> {
            if is_cancelled() {
                return Err(timed_out());
            }
            Ok(())
        };
        // Stops a call inside the interpreter too. Without a flag there is nothing to check,
        // and the interpreter runs exactly as it does without one.
        let cancel_check: Option<&(dyn Fn() -> bool + Sync)> =
            cancelled.is_some().then_some(&is_cancelled);
        check_cancelled()?;

        let store_db = StoreVmDatabase::new_with_state_view(self.storage.clone(), base.clone())
            .map_err(internal)?;
        // Shared with each block's `SimulationVmDatabase` instead of deep-copied into it:
        // `Arc::make_mut` then pays for at most one copy per block, and only while a
        // database built from the previous contents is still alive.
        let mut overlay = Arc::new(SimulationOverlay::new(base.number));
        // Format v2/v6 inline-Merkle storage (`EthrexDB`) stores no tries: a private branch of
        // the base block takes each root step's changes instead. One step per block, and one
        // more ahead of each block whose overrides write storage.
        let mut state_roots = if self.storage.is_inline_merkle_v2() {
            let max_depth = blocks.len()
                + blocks
                    .iter()
                    .filter(|block| {
                        block
                            .spec
                            .state_overrides
                            .values()
                            .any(StateOverride::writes_storage)
                    })
                    .count();
            match self
                .storage
                .begin_flat_v2_preview_branch(
                    base.number,
                    base_hash,
                    base.state_root,
                    max_depth.max(1),
                    SIMULATION_BRANCH_OVERLAY_BYTES,
                )
                .map_err(store_error)?
            {
                Some(branch) => StateRootSource::Branch(branch),
                None => StateRootSource::Unavailable,
            }
        } else {
            match store_db.state_view() {
                Some(view) => StateRootSource::Tries(SimulatedStateRoots::over(view.clone())?),
                None => match SimulatedStateRoots::open(&self.storage, base.state_root)? {
                    Some(tries) => StateRootSource::Tries(tries),
                    None => StateRootSource::Cumulative { base_hash },
                },
            }
        };
        let mut budget_remaining = if request.gas_cap == 0 {
            u64::MAX
        } else {
            request.gas_cap
        };
        let mut parent = base;
        let mut results = Vec::with_capacity(blocks.len());

        for sanitized in blocks {
            check_cancelled()?;
            let mut header =
                make_sim_header(&parent, &sanitized, &chain_config, request.validation)?;
            let fork = chain_config.fork(header.timestamp);

            // State overrides are applied prior to execution of the block and
            // become part of the overlay (and thus the state root).
            let mut changes = BlockChanges::default();
            let mut pre_execution_root = parent.state_root;
            let state_writes: Vec<(&Address, &StateOverride)> = sanitized
                .spec
                .state_overrides
                .iter()
                .filter(|(_, override_)| override_.has_state_write())
                .collect();
            if !state_writes.is_empty() {
                // Overrides whose rows alone overflow the branch's budget fail the request
                // anyway, so they fail before any of them is copied or its slots collected.
                let override_slots = state_writes.iter().fold(0usize, |slots, (_, override_)| {
                    slots.saturating_add(match &override_.storage_mode {
                        StorageMode::None => 0,
                        StorageMode::Replace(map) | StorageMode::Diff(map) => map.len(),
                    })
                });
                state_roots.ensure_overrides_fit(state_writes.len(), override_slots)?;
                // Every override reads the state from before any of them, and the reading
                // database is dropped before the merge, so the overlay is changed in place
                // rather than copied.
                let pre_db = SimulationVmDatabase::new(store_db.clone(), overlay.clone());
                let mut override_updates = Vec::with_capacity(state_writes.len());
                for (address, override_) in state_writes {
                    check_cancelled()?;
                    override_updates.push(state_override_to_update(
                        *address,
                        override_.clone(),
                        &pre_db,
                    )?);
                }
                drop(pre_db);
                let overlay_mut = Arc::make_mut(&mut overlay);
                for update in override_updates {
                    changes.merge(overlay_mut, update);
                }
                // The calls read each account's storage root (`has_storage`, for the EIP-7610
                // create-collision check), so storage an override writes gets its root first,
                // from a root step of its own ahead of the block's.
                if sanitized
                    .spec
                    .state_overrides
                    .values()
                    .any(StateOverride::writes_storage)
                {
                    check_cancelled()?;
                    pre_execution_root = state_roots.apply(
                        &self.storage,
                        overlay_mut,
                        std::mem::take(&mut changes),
                        pre_execution_root,
                    )?;
                }
            }
            // The overrides' merge and root step can take long on a large override set; a
            // request cancelled meanwhile stops before the block's system calls.
            check_cancelled()?;

            let sim_db = SimulationVmDatabase::new(store_db.clone(), overlay.clone());
            let mut evm = self.new_evm(sim_db).map_err(internal)?;
            // The other half of a State Override Set: the account overlay above feeds
            // reads, while `movePrecompileToAddress` changes precompile *dispatch*, which
            // is EVM configuration rather than state. Installed per block: each simulated
            // block derives a fresh active-precompile set instead of carrying relocations
            // forward.
            evm.set_precompile_moves(precompile_moves(&sanitized.spec.state_overrides));

            // EIP-7928: an Amsterdam block commits to its Block Access List, so a
            // simulated one has to record it. Enabled *before* the pre-execution system
            // calls, as the payload builder does, so the EIP-4788/2935 writes land in the
            // BAL: index 0 is the pre-execution phase, transaction i takes i + 1, and the
            // post-execution phase takes call_count + 1. Recorded per block: each simulated
            // block builds a fresh BAL.
            let records_bal = is_l1 && fork >= Fork::Amsterdam;
            if records_bal {
                evm.enable_bal_recording();
                evm.set_bal_index(0);
            }

            // Pre-execution system calls (EIP-4788 beacon root, EIP-2935 block
            // hash history) run for every simulated block, gap-filled ones
            // included; the history writes are what make BLOCKHASH work.
            if is_l1 {
                evm.apply_system_calls(&header).map_err(internal)?;
            }

            let call_count = sanitized.spec.calls.len();
            let mut transactions = Vec::with_capacity(call_count);
            let mut senders = Vec::with_capacity(call_count);
            let mut receipts = Vec::with_capacity(call_count);
            let mut calls = Vec::with_capacity(call_count);
            let mut block_logs: Vec<Log> = Vec::new();
            let mut gas_tally = BlockGasTally {
                validation: request.validation,
                ..Default::default()
            };
            let mut blob_gas_used: u64 = 0;
            let mut cumulative_gas_spent: u64 = 0;

            for (call_index, call) in sanitized.spec.calls.iter().enumerate() {
                check_cancelled()?;
                // Set before the transaction is built, so the nonce read below is
                // attributed to this transaction rather than to the previous one.
                if records_bal {
                    evm.set_bal_index(u32::try_from(call_index + 1).unwrap_or(u32::MAX));
                }
                let (tx, sender, gas_capped) = build_sim_transaction(
                    call,
                    &header,
                    chain_config.chain_id,
                    fork,
                    &gas_tally,
                    budget_remaining,
                    &mut evm,
                )?;
                let report = match evm.execute_tx_simulate_with_cancel(
                    &tx,
                    &header,
                    &mut cumulative_gas_spent,
                    sender,
                    &sim_config,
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

                gas_tally.add(report.gas_used, report.state_gas_used);
                budget_remaining = budget_remaining.saturating_sub(report.gas_used);
                blob_gas_used += (tx.blob_versioned_hashes().len() * GAS_PER_BLOB as usize) as u64;

                // Trace-transfer logs go to the per-call results but must stay
                // out of receipts, the logs bloom and request extraction.
                let real_logs: Vec<Log> = if request.trace_transfers {
                    report
                        .logs
                        .iter()
                        .filter(|log| log.address != TRACE_TRANSFER_ADDRESS)
                        .cloned()
                        .collect()
                } else {
                    report.logs.clone()
                };
                let receipt = Receipt::new(
                    tx.tx_type(),
                    report.is_success(),
                    cumulative_gas_spent,
                    real_logs.clone(),
                );

                // Pre-EIP-7778 `gas_used` is already post-refund, so the
                // pre-refund figure is reconstructed from the refund counter.
                let max_used_gas = if fork >= Fork::Amsterdam {
                    report.gas_used
                } else {
                    report.gas_spent + report.gas_refunded
                };
                let call_result = match &report.result {
                    TxResult::Success => SimulatedCallResult {
                        success: true,
                        return_data: report.output.clone(),
                        gas_used: report.gas_spent,
                        max_used_gas,
                        logs: report.logs.clone(),
                        error: None,
                    },
                    TxResult::Revert(vm_error) => {
                        let error = if vm_error.is_revert_opcode() {
                            SimulatedCallError::Revert {
                                output: report.output.clone(),
                            }
                        } else {
                            let mut reason = vm_error.to_string();
                            if gas_capped {
                                reason +=
                                    " (gas limit was capped by the RPC server's global gas cap)";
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

                if call_result.success {
                    block_logs.extend(real_logs);
                }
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

            if !sanitized.spec.overrides.withdrawals.is_empty() {
                evm.process_withdrawals(&sanitized.spec.overrides.withdrawals)
                    .map_err(internal)?;
            }

            // EIP-7685 request system calls (withdrawal/consolidation queues).
            if is_l1 && chain_config.is_prague_activated(header.timestamp) {
                let requests = evm.extract_requests(&receipts, &header).map_err(internal)?;
                let encoded: Vec<_> = requests.iter().map(|request| request.encode()).collect();
                header.requests_hash = Some(compute_requests_hash(&encoded));
            }

            // Taken once every phase has been recorded; `None` before Amsterdam, which
            // leaves the header field unset as a pre-fork block requires.
            header.block_access_list_hash =
                evm.take_bal().map(|bal| bal.compute_hash(&NativeCrypto));

            // Dropping the EVM releases its handle on the overlay, so the writes below
            // land in place rather than on a copy.
            let updates = evm.get_state_transitions().map_err(internal)?;
            drop(evm);
            let overlay_mut = Arc::make_mut(&mut overlay);
            for update in updates {
                changes.merge(overlay_mut, update);
            }

            check_cancelled()?;
            header.state_root =
                state_roots.apply(&self.storage, overlay_mut, changes, pre_execution_root)?;
            check_cancelled()?;
            // A block without transactions, such as one filling a gap in the requested
            // numbers, has the empty roots and bloom; nothing needs building for them.
            header.transactions_root = if transactions.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                compute_transactions_root(&transactions, &NativeCrypto)
            };
            header.receipts_root = if receipts.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                compute_receipts_root(&receipts, &NativeCrypto)
            };
            header.logs_bloom = if block_logs.is_empty() {
                Default::default()
            } else {
                bloom_from_logs(&block_logs, &NativeCrypto)
            };

            let body = BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: chain_config
                    .is_shanghai_activated(header.timestamp)
                    .then(|| sanitized.spec.overrides.withdrawals.clone()),
            };
            let block = Block::new(header, body);
            let block_hash = block.header.hash();
            Arc::make_mut(&mut overlay).insert_block_hash(block.header.number, block_hash);
            parent = block.header.clone();
            results.push(SimulatedBlock {
                block,
                receipts,
                calls,
                senders,
            });
        }
        Ok(results)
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
        let header = make_sim_header(&parent, &sanitized, &chain_config, false).unwrap();
        assert_eq!(header.coinbase, parent.coinbase);
        assert_eq!(header.gas_limit, parent.gas_limit);
        assert_eq!(header.base_fee_per_gas, Some(0));
        assert_eq!(header.number, 101);
        assert_eq!(header.timestamp, 1012);
        assert_eq!(header.parent_hash, parent.hash());

        let validated = make_sim_header(&parent, &sanitized, &chain_config, true).unwrap();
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
        let header = make_sim_header(&parent, &sanitized, &chain_config, false).unwrap();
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
        assert_eq!(compute_receipts_root(&[], &NativeCrypto), *EMPTY_TRIE_HASH);
        assert_eq!(
            bloom_from_logs(&[], &NativeCrypto),
            ethrex_common::Bloom::default()
        );
    }

    /// Each simulated block's root, from the tries changed block by block, SHALL equal the
    /// root the commit path gives applying every update of every block so far, in order, to
    /// the base state, through the changes [`root_test_blocks`] lists.
    #[tokio::test]
    async fn incremental_roots_match_the_cumulative_application() {
        let (store, genesis) = store_at_genesis().await;
        let blocks = root_test_blocks();
        let mut roots = SimulatedStateRoots::open(&store, genesis.state_root)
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
            let root = roots.apply(&mut overlay, changes, parent_root).unwrap();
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
                    SIMULATION_BRANCH_OVERLAY_BYTES,
                )
                .unwrap()
                .unwrap(),
        );
        let mut tries = StateRootSource::Tries(
            SimulatedStateRoots::open(&tries_store, genesis.state_root)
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
                .apply(&store, &mut branch_overlay, branch_changes, parent_root)
                .unwrap();
            let one_shot = store
                .preview_account_updates_state_root(genesis.hash(), &applied)
                .unwrap()
                .unwrap();
            assert_eq!(root, one_shot, "block {number}");
            assert_eq!(
                root,
                tries
                    .apply(&tries_store, &mut tries_overlay, tries_changes, parent_root)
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

    /// A block that changes nothing SHALL keep its parent's root without touching the
    /// tries, and a block that undoes every change SHALL give back the base root.
    #[tokio::test]
    async fn unchanged_and_reverted_blocks_keep_their_roots() {
        let (store, genesis) = store_at_genesis().await;
        let mut roots = SimulatedStateRoots::open(&store, genesis.state_root)
            .unwrap()
            .unwrap();
        let mut overlay = SimulationOverlay::new(genesis.number);
        let sentinel = H256::repeat_byte(0x77);
        assert_eq!(
            roots
                .apply(&mut overlay, BlockChanges::default(), sentinel)
                .unwrap(),
            sentinel
        );
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(99, 9)), &[(1, 0)], false),
        );
        let changed = roots
            .apply(&mut overlay, changes, genesis.state_root)
            .unwrap();
        assert_ne!(changed, genesis.state_root);
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(1, 0)), &[(1, 5)], false),
        );
        assert_eq!(
            roots.apply(&mut overlay, changes, changed).unwrap(),
            genesis.state_root
        );
    }

    /// A state the node does not hold SHALL open no tries, leaving the roots to the
    /// cumulative application.
    #[tokio::test]
    async fn a_missing_base_state_opens_no_tries() {
        let (store, _) = store_at_genesis().await;
        assert!(
            SimulatedStateRoots::open(&store, H256::repeat_byte(0x42))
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
    use ethrex_common::types::{Genesis, GenesisAccount};
    use ethrex_storage::{EngineType, StoreConfig};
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
            terminal_total_difficulty: Some(0),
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), validation))
            .unwrap();
        let simulated = inline
            .simulate_v1(request(&base, blocks, validation))
            .unwrap();
        assert_eq!(simulated.len(), 12);
        assert_same_blocks(&expected, &simulated);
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), false))
            .unwrap();
        let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
        assert_same_blocks(&expected, &simulated);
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

    /// A request whose changes outgrow the branch's overlay budget SHALL fail with a client
    /// limit, refused before the branch builds anything since the rows alone are too many, and
    /// one cancelled before it starts SHALL stop, both leaving the canonical state untouched.
    #[tokio::test]
    async fn an_oversized_or_cancelled_simulation_fails_without_touching_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let (_, inline, store, base) = stores(l1_genesis(false), dir.path()).await;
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
        let err = inline
            .simulate_v1(request(&base, vec![oversized], false))
            .unwrap_err();
        assert!(
            matches!(&err, SimulationError::ClientLimit(message) if message.contains("overlay")),
            "{err:?}"
        );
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), false))
            .unwrap();
        let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
        assert_same_blocks(&expected, &simulated);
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), false))
            .unwrap();
        let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
        assert_same_blocks(&expected, &simulated);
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), false))
            .unwrap();
        let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
        assert_same_blocks(&expected, &simulated);
        assert_eq!(simulated[0].block.header.state_root, base.state_root);
    }

    /// An empty `stateDiff` SHALL write nothing: on an absent account in a block that changes
    /// nothing else, no account appears and the block keeps the base root. It is neither
    /// materialized nor a storage write, the two conditions under which an override takes a
    /// branch layer, so the branch takes none. An empty `state` still wipes the storage.
    #[tokio::test]
    async fn an_empty_state_diff_writes_no_state() {
        let empty_diff = StateOverride {
            storage_mode: StorageMode::Diff(BTreeMap::new()),
            ..Default::default()
        };
        assert!(!empty_diff.has_state_write());
        assert!(!empty_diff.writes_storage());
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
        let expected = memory
            .simulate_v1(request(&base, blocks.clone(), false))
            .unwrap();
        let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
        assert_same_blocks(&expected, &simulated);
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
        for (index, case) in cases.iter().enumerate() {
            for creation in creations(index) {
                let blocks = (case.blocks)(creation.target(), creation.call());
                let expected = memory
                    .simulate_v1(request(&base, blocks.clone(), false))
                    .unwrap();
                let simulated = inline.simulate_v1(request(&base, blocks, false)).unwrap();
                assert_same_blocks(&expected, &simulated);
                let (last, earlier) = simulated.split_last().unwrap();
                for block in earlier {
                    assert!(
                        block.calls.iter().all(|call| call.success),
                        "{}: {creation:?}: {:?}",
                        case.name,
                        block.calls
                    );
                }
                assert_eq!(
                    creation.created(last.calls.last().unwrap()),
                    !case.collides,
                    "{}: {creation:?}",
                    case.name
                );
            }
        }
        assert_untouched(&store, head, &base);
    }
}
