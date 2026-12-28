//! `eth_simulateV1` simulation engine.
//!
//! Executes a chain of simulated blocks on top of a base block without
//! committing anything: state chains across blocks through a cumulative
//! [`SimulationOverlay`], per-block state roots come from tries of the base block's state
//! changed in memory by each block in turn (see [`SimulatedStateRoots`]), and each
//! simulated block is assembled with real transaction/receipt roots so the response
//! matches `eth_getBlockByHash` output.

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
        FrameReceipt, GenericTransaction, LegacyTransaction, Log, Receipt, Transaction, TxKind,
        Withdrawal, bloom_from_logs, calc_excess_blob_gas, calculate_base_fee_per_gas,
        compute_receipts_root, compute_transactions_root, compute_withdrawals_root,
        requests::compute_requests_hash, tx_fields::AuthorizationTuple,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{StateView, Store, hash_address, hash_key};
use ethrex_trie::Trie;
use ethrex_vm::{
    SimTxConfig, SimulationTxError, TRACE_TRANSFER_ADDRESS, TxResult, TxValidationError,
    backends::levm::get_max_allowed_gas_limit,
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
    /// Interleaved execution + trace-transfer logs; empty for failed calls, except those of
    /// the frames of a frame transaction that did not fail.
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
    #[error("internal error: {0}")]
    Internal(String),
}

fn internal(err: impl std::fmt::Display) -> SimulationError {
    SimulationError::Internal(err.to_string())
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
/// active, and every chain this engine can simulate is post-merge. A parent whose excess blob
/// gas has no next one is an error unless the block overrides it.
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

    let excess_blob_gas = if !chain_config.is_cancun_activated(timestamp) {
        None
    } else if let Some(excess_blob_gas) = overrides.excess_blob_gas {
        Some(excess_blob_gas)
    } else if parent.excess_blob_gas.is_some()
        && let Some(schedule) = chain_config.get_fork_blob_schedule(timestamp)
    {
        let excess_blob_gas = calc_excess_blob_gas(parent, schedule, fork).ok_or_else(|| {
            internal(format!(
                "no excess blob gas follows the one of block {}",
                parent.number
            ))
        })?;
        Some(excess_blob_gas)
    } else {
        Some(0)
    };

    Ok(BlockHeader {
        parent_hash: parent.hash(),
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
/// `balance`) keep the other account fields. Overrides become part of the
/// simulated state roots, matching geth (overrides are plain state writes).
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
    /// already holds; `parent_root` when the block changed nothing.
    fn apply(
        &mut self,
        overlay: &SimulationOverlay,
        changes: BlockChanges,
        parent_root: H256,
    ) -> Result<H256, SimulationError> {
        if changes.0.is_empty() {
            return Ok(parent_root);
        }
        for (address, touched) in changes.0 {
            let Some(change) = overlay.get_update(&address) else {
                continue;
            };
            let hashed_address = hash_address(&address);
            if change.removed {
                self.state_trie.remove(&hashed_address).map_err(internal)?;
                self.storage_tries.remove(&address);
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
            self.state_trie
                .insert(hashed_address, account.encode_to_vec())
                .map_err(internal)?;
        }
        Ok(self.state_trie.hash_no_commit_sequential(&NativeCrypto))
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
    let sender = call.from;
    let nonce = match call.nonce {
        Some(nonce) => nonce,
        None => evm.get_account_nonce(sender).map_err(internal)?,
    };
    let remaining_block_gas = gas_tally.remaining(header.gas_limit, fork);
    if call.is_frame() {
        if fork < Fork::Hegota {
            return Err(SimulationError::InvalidTx(
                TxValidationError::FrameTxPreFork,
            ));
        }
        let tx = call
            .to_frame_transaction(chain_id, nonce, U256::zero())
            .map_err(|error| SimulationError::InvalidParams(error.to_string()))?;
        // Its frames declare the gas it may use, so there is no limit to lower to what is left.
        let max_gas = tx.max_gas();
        if !gas_tally.allows(max_gas, header.gas_limit, fork) {
            return Err(SimulationError::BlockGasLimitReached {
                requested: max_gas,
                remaining: remaining_block_gas,
            });
        }
        if max_gas > budget_remaining {
            return Err(SimulationError::InvalidParams(format!(
                "the frames take up to {max_gas} gas, above the {budget_remaining} left of the \
                 RPC gas cap"
            )));
        }
        return Ok((Transaction::FrameTransaction(tx), sender, false));
    }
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
        let store_db = StoreVmDatabase::new_with_state_view(self.storage.clone(), base.clone())
            .map_err(internal)?;
        // Shared with each block's `SimulationVmDatabase` instead of deep-copied into it:
        // `Arc::make_mut` then pays for at most one copy per block, and only while a
        // database built from the previous contents is still alive.
        let mut overlay = Arc::new(SimulationOverlay::new(base.number));
        // `None` when no snapshot of the base state opens OR on Format v2/v6 inline-Merkle
        // storage (`EthrexDB`) where legacy mutable state/storage tries are not stored and
        // roots are computed natively via `preview_account_updates_state_root`.
        let mut state_roots = if self.storage.is_inline_merkle_v2() {
            None
        } else {
            match store_db.state_view() {
                Some(view) => Some(SimulatedStateRoots::over(view.clone())?),
                None => SimulatedStateRoots::open(&self.storage, base.state_root)?,
            }
        };
        let mut budget_remaining = if request.gas_cap == 0 {
            u64::MAX
        } else {
            request.gas_cap
        };
        let mut parent = base;
        let mut results = Vec::with_capacity(blocks.len());

        let cancelled = request.cancelled;
        let check_cancelled = || -> Result<(), SimulationError> {
            if cancelled
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                return Err(SimulationError::Internal(
                    "eth_simulateV1 timeout".to_string(),
                ));
            }
            Ok(())
        };

        for sanitized in blocks {
            check_cancelled()?;
            let mut header =
                make_sim_header(&parent, &sanitized, &chain_config, request.validation)?;
            let fork = chain_config.fork(header.timestamp);

            // State overrides are applied prior to execution of the block and
            // become part of the overlay (and thus the state root).
            let mut changes = BlockChanges::default();
            if !sanitized.spec.state_overrides.is_empty() {
                let pre_db = SimulationVmDatabase::new(store_db.clone(), overlay.clone());
                for (address, override_) in sanitized.spec.state_overrides.clone() {
                    if override_.is_noop() {
                        continue;
                    }
                    let update = state_override_to_update(address, override_, &pre_db)?;
                    changes.merge(Arc::make_mut(&mut overlay), update);
                }
            }

            let sim_db = SimulationVmDatabase::new(store_db.clone(), overlay.clone());
            let mut evm = self.new_evm(sim_db).map_err(internal)?;
            // The other half of a State Override Set: the account overlay above feeds
            // reads, while `movePrecompileToAddress` changes precompile *dispatch*, which
            // is EVM configuration rather than state. Installed per block, matching geth,
            // which derives a fresh active-precompile set for each simulated block instead
            // of carrying relocations forward.
            evm.set_precompile_moves(precompile_moves(&sanitized.spec.state_overrides));

            // EIP-7928: an Amsterdam block commits to its Block Access List, so a
            // simulated one has to record it. Enabled *before* the pre-execution system
            // calls, as the payload builder does, so the EIP-4788/2935 writes land in the
            // BAL: index 0 is the pre-execution phase, transaction i takes i + 1, and the
            // post-execution phase takes call_count + 1. Recorded per block, matching
            // geth and reth, which both build a fresh BAL for each simulated block.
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
                let report = match evm.execute_tx_simulate(
                    &tx,
                    &header,
                    &mut cumulative_gas_spent,
                    sender,
                    &sim_config,
                ) {
                    Ok(result) => result,
                    // Validation failures abort the whole request; reverts and
                    // halts below are per-call results with the tx included.
                    Err(SimulationTxError::Validation(validation_error)) => {
                        return Err(SimulationError::InvalidTx(validation_error));
                    }
                    Err(SimulationTxError::Evm(evm_error)) => return Err(internal(evm_error)),
                };

                gas_tally.add(report.gas_used, report.state_gas_used);
                budget_remaining = budget_remaining.saturating_sub(report.gas_used);
                blob_gas_used += (tx.blob_versioned_hashes().len() * GAS_PER_BLOB as usize) as u64;

                // Trace-transfer logs go to the per-call results but must stay
                // out of receipts, the logs bloom and request extraction.
                let real_logs = |logs: &[Log]| -> Vec<Log> {
                    logs.iter()
                        .filter(|log| {
                            !request.trace_transfers || log.address != TRACE_TRANSFER_ADDRESS
                        })
                        .cloned()
                        .collect()
                };
                let mut receipt = Receipt::new(
                    tx.tx_type(),
                    report.is_success(),
                    cumulative_gas_spent,
                    real_logs(&report.logs),
                );
                receipt.payer = report.payer_address;
                receipt.frame_receipts = report.frame_results.as_ref().map(|frames| {
                    frames
                        .iter()
                        .map(|(status, gas_used, state_gas_used, logs)| FrameReceipt {
                            status: *status,
                            gas_used: *gas_used,
                            state_gas_used: *state_gas_used,
                            logs: real_logs(logs),
                        })
                        .collect()
                });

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
                            // Those of the frames of a frame transaction that did not fail.
                            logs: if receipt.logs_count_for_queries() {
                                report.logs.clone()
                            } else {
                                Vec::new()
                            },
                            error: Some(error),
                        }
                    }
                };

                if receipt.logs_count_for_queries() {
                    block_logs.extend(receipt.logs.iter().cloned());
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
            header.state_root = match state_roots.as_mut() {
                Some(state_roots) => state_roots.apply(&overlay, changes, parent.state_root)?,
                None if self.storage.is_inline_merkle_v2() => {
                    if changes.0.is_empty() {
                        parent.state_root
                    } else {
                        let updates = overlay.updates_vec();
                        self.storage
                            .preview_account_updates_state_root(base_hash, &updates)
                            .map_err(internal)?
                            .ok_or_else(|| {
                                SimulationError::Internal("base block state not found".to_string())
                            })?
                    }
                }
                None => {
                    // The cumulative changes applied to the base block's trie.
                    let updates = overlay.updates_vec();
                    self.storage
                        .apply_account_updates_batch(base_hash, &updates)
                        .map_err(internal)?
                        .ok_or_else(|| {
                            SimulationError::Internal("base block state not found".to_string())
                        })?
                        .state_trie_hash
                }
            };
            check_cancelled()?;
            // A block without transactions, such as one filling a gap in the requested
            // numbers, has the empty roots and bloom; nothing needs building for them.
            header.transactions_root = if transactions.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                compute_transactions_root(&transactions, &NativeCrypto).map_err(internal)?
            };
            header.receipts_root = if receipts.is_empty() {
                *EMPTY_TRIE_HASH
            } else {
                compute_receipts_root(&receipts, &NativeCrypto).map_err(internal)?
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

    /// A block on a parent whose excess blob gas and blob gas used pass 64 bits is an error,
    /// not a block with some other blob base fee, unless it overrides its excess blob gas.
    #[test]
    fn a_header_needs_an_excess_blob_gas_that_follows_its_parents() {
        let chain_config = ChainConfig {
            cancun_time: Some(0),
            ..Default::default()
        };
        let parent = BlockHeader {
            excess_blob_gas: Some(u64::MAX),
            blob_gas_used: Some(1),
            ..base_header(100, 1000)
        };
        let header = |excess_blob_gas: Option<u64>| {
            let sanitized = SanitizedBlock {
                spec: SimulationBlockSpec {
                    overrides: SimBlockOverrides {
                        excess_blob_gas,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                number: 101,
                timestamp: 1012,
            };
            make_sim_header(&parent, &sanitized, &chain_config, false)
        };
        assert!(matches!(header(None), Err(SimulationError::Internal(_))));
        assert_eq!(header(Some(5)).unwrap().excess_blob_gas, Some(5));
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
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let header = store.get_block_header(0).unwrap().unwrap();
        (store, header)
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

    fn removed(at: u8, info: Option<AccountInfo>) -> AccountUpdate {
        let mut update = AccountUpdate::removed(address(at));
        update.info = info;
        update
    }

    /// Each simulated block's root, from the tries changed block by block, SHALL equal the
    /// root of every block's changes so far applied to the base state at once, through
    /// account creation, balance, nonce and storage changes, slots set to zero, storage
    /// reset by a replacing override, destruction, re-creation over a destroyed account
    /// (in a later block, in the same update, and in a later update of the same block),
    /// storage-only changes to absent and destroyed accounts, and blocks that change
    /// nothing.
    /// The roots and bloom set directly for a block without transactions SHALL be the ones
    /// built from its empty lists.
    #[test]
    fn empty_block_roots_match_the_built_ones() {
        assert_eq!(
            compute_transactions_root(&[], &NativeCrypto),
            Ok(*EMPTY_TRIE_HASH)
        );
        assert_eq!(
            compute_receipts_root(&[], &NativeCrypto),
            Ok(*EMPTY_TRIE_HASH)
        );
        assert_eq!(
            bloom_from_logs(&[], &NativeCrypto),
            ethrex_common::Bloom::default()
        );
    }

    #[tokio::test]
    async fn incremental_roots_match_the_cumulative_application() {
        let (store, genesis) = store_at_genesis().await;
        let blocks: Vec<Vec<AccountUpdate>> = vec![
            vec![
                update(0xa, Some(info(10, 1)), &[(1, 9), (2, 0)], false),
                update(0xd, Some(info(0, 1)), &[(4, 1)], false),
                update(0xb, None, &[(5, 3)], false),
            ],
            vec![],
            vec![
                removed(0xc, None),
                update(0xa, Some(info(11, 1)), &[(7, 8)], true),
                update(0xd, None, &[(4, 0)], false),
            ],
            vec![
                update(0xc, Some(info(5, 0)), &[(3, 1)], false),
                update(0xa, None, &[(7, 9), (8, 1)], false),
                update(0xe, None, &[(9, 2)], false),
            ],
            vec![
                removed(0xc, Some(info(6, 0))),
                removed(0xa, None),
                update(0xa, Some(info(12, 0)), &[(1, 4)], false),
            ],
            vec![
                update(0xb, Some(info(2, 0)), &[], true),
                removed(0xf, None),
                update(0xc, None, &[(3, 0), (10, 10)], false),
            ],
            vec![
                update(0xf, None, &[(11, 1)], false),
                update(0xd, Some(info(1, 2)), &[], false),
            ],
            vec![],
        ];
        let mut roots = SimulatedStateRoots::open(&store, genesis.state_root)
            .unwrap()
            .unwrap();
        let mut overlay = SimulationOverlay::new(genesis.number);
        let mut parent_root = genesis.state_root;
        for (number, block) in blocks.into_iter().enumerate() {
            let mut changes = BlockChanges::default();
            for update in block {
                changes.merge(&mut overlay, update);
            }
            let root = roots.apply(&overlay, changes, parent_root).unwrap();
            let expected = store
                .apply_account_updates_batch(genesis.hash(), &overlay.updates_vec())
                .unwrap()
                .unwrap()
                .state_trie_hash;
            assert_eq!(root, expected, "block {number}");
            parent_root = root;
        }
        assert_ne!(parent_root, genesis.state_root);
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
                .apply(&overlay, BlockChanges::default(), sentinel)
                .unwrap(),
            sentinel
        );
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(99, 9)), &[(1, 0)], false),
        );
        let changed = roots.apply(&overlay, changes, genesis.state_root).unwrap();
        assert_ne!(changed, genesis.state_root);
        let mut changes = BlockChanges::default();
        changes.merge(
            &mut overlay,
            update(0xa, Some(info(1, 0)), &[(1, 5)], false),
        );
        assert_eq!(
            roots.apply(&overlay, changes, changed).unwrap(),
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
