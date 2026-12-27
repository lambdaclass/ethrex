//! Transaction execution (`fork.py:process_transaction`, `check_transaction`,
//! `update_sender_state`, `disburse_gas_fees`; `transactions.py:validate_transaction`;
//! `vm/interpreter.py:process_top_level`, `create_evm`, `process_call`).
//!
//! A transaction is admitted (chain id, sender, static validity, block capacity, fees, nonce,
//! balance, sender code), charged, run as one top-level frame, settled and paid for, then
//! committed to the overlay. Any rejection comes before the first write, so a rejected
//! transaction leaves the state as it found it.
//!
//! Every frame of the transaction runs in `crate::frames`'s frame stack, a precompile's
//! (`crate::precompiles`) included.
//!
//! A system transaction (`fork.py:process_unchecked_system_transaction`) runs the same top
//! level from `SYSTEM_ADDRESS`, without admission, fees or settlement.

use alloc::vec::Vec;

use crypto::{Crypto, KECCAK_EMPTY};
use primitives::uint::Wide;
use primitives::{Address, B256, HashTable, U256};

use crate::delegation::{self, Applied};
use crate::fork::Fork;
use crate::frames::{self, TopFrame, TopKind};
use crate::gas::{self, GasMeter, IntrinsicGas, Settlement};
use crate::interpreter::{Exception, Frame, Halt, Host, Pool, Step};
use crate::logs::{Logs, SYSTEM_ADDRESS};
use crate::precompiles;
use crate::state::{Account, Fatal, SlotRef, State, StateSource};
use crate::system;
use crate::transaction::{self, CheckedList, Transaction, TxType};

pub use crate::environment::{BlockEnv, TxEnv};

/// The block's running counters (`vm/__init__.py:BlockOutput`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockGas {
    /// EIP-7778: execution gas before refunds, with the calldata floor.
    pub execution_gas_used: u64,
    pub state_gas_used: u64,
    pub blob_gas_used: u64,
    /// What senders paid: after refunds, with the floor.
    pub cumulative_gas_used: u64,
}

/// What execution reached that it does not run there: a state opcode in a frame without
/// state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    Opcode(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxError {
    /// The transaction is invalid: decoding, the chain id, the signature, `validate_transaction`
    /// or `check_transaction` raised, before any write.
    Invalid,
    Blocked(Feature),
    /// The block is invalid, whatever the transaction: a read failed or a spec integer left
    /// its range.
    Fatal(Fatal),
}

impl From<Fatal> for TxError {
    fn from(fatal: Fatal) -> Self {
        Self::Fatal(fatal)
    }
}

impl From<trie::StateError> for TxError {
    fn from(error: trie::StateError) -> Self {
        Self::Fatal(Fatal::State(error))
    }
}

/// A transaction that ran: what its receipt needs besides its logs, which are left in the
/// [`Logs`] buffer, and the top frame's output, which [`Pool::last_output`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Executed {
    pub succeeded: bool,
    pub gas_used: u64,
    /// The exceptional halt that ended the top frame or its preparation; `None` when it
    /// succeeded or reverted.
    pub exception: Option<Exception>,
}

/// What `check_transaction` admits.
struct Admitted {
    sender: Address,
    /// `recipient`: `to`, or for a contract creation the address it deploys to.
    target: Address,
    gas: u64,
    effective_gas_price: U256,
    blob_gas: u64,
    blob_gas_price: U256,
    intrinsic: IntrinsicGas,
    execution_gas_grant: u64,
    state_gas_reservoir: u64,
    /// A system transaction (`process_unchecked_system_transaction`), which under BPO2's rules
    /// warms nothing.
    system: bool,
}

/// The overlay, the environments and the logs of one transaction as the interpreter's
/// [`Host`].
pub struct TxHost<'h, 'a, S, C> {
    pub state: &'h mut State<'a, S>,
    pub crypto: &'h C,
    pub block: &'h BlockEnv<'h>,
    pub tx: &'h TxEnv<'h>,
    pub logs: &'h mut Logs,
    /// Where a call made in place ([`Host::call_in_place`]) leaves its precompile's output;
    /// `None` gives every call a frame of its own.
    pub precompile_output: Option<&'h mut [u8; precompiles::OUTPUT_MAX]>,
}

impl<'a, S: StateSource<'a>, C: Crypto> Host for TxHost<'_, 'a, S, C> {
    const STATE: bool = true;

    type Slot = SlotRef;

    fn slot(&mut self, address: &Address, key: &B256) -> SlotRef {
        self.state.slot(address, key)
    }

    fn is_slot_warm(&mut self, slot: &SlotRef) -> bool {
        self.state.is_slot_warm_at(slot)
    }

    fn slot_is_warm(&self, address: &Address, key: &B256) -> bool {
        self.state.is_slot_warm(address, key)
    }

    fn is_account_warm(&self, address: &Address) -> bool {
        self.state.is_account_warm(address)
    }

    fn warm_slot(&mut self, slot: &SlotRef) {
        self.state.warm_slot_at(slot);
    }

    fn warm_storage_at(&mut self, slot: &SlotRef) -> Option<U256> {
        self.state.warm_storage_at(slot)
    }

    fn storage(&mut self, slot: &SlotRef) -> Result<U256, Fatal> {
        self.state.storage_at(slot, self.crypto)
    }

    fn storage_original(&mut self, slot: &SlotRef) -> Result<U256, Fatal> {
        Ok(self.state.storage_original_at(slot, self.crypto)?)
    }

    fn set_storage(&mut self, slot: &SlotRef, value: U256) {
        self.state.set_storage_at(slot, value);
    }

    fn transient(&mut self, address: &Address, key: &B256) -> U256 {
        // Here and not in `State::transient`, which `State::set_transient` calls inside the tag.
        crypto::profile_scope!(State);
        self.state.transient(address, key)
    }

    fn set_transient(&mut self, address: &Address, key: &B256, value: U256) {
        self.state.set_transient(address, key, value);
    }

    fn warm_account(&mut self, address: &Address) -> bool {
        self.state.warm_account(address)
    }

    fn account(&mut self, address: &Address) -> Result<Account, Fatal> {
        self.state.account_or_empty(address, self.crypto)
    }

    fn account_uncached(&mut self, address: &Address) -> Result<Account, Fatal> {
        Ok(self
            .state
            .account_uncached(address, self.crypto)?
            .unwrap_or_else(|| *self.state.empty_account()))
    }

    fn code(&mut self, code_hash: &B256) -> Result<&[u8], Fatal> {
        Ok(self.state.code(code_hash)?)
    }

    fn increment_nonce(&mut self, address: &Address) -> Result<(), Fatal> {
        self.state.increment_nonce(address, self.crypto)
    }

    fn transfer(&mut self, from: &Address, to: &Address, amount: U256) -> Result<(), Fatal> {
        self.state.move_ether(from, to, amount, self.crypto)
    }

    fn transfer_log(&mut self, from: &Address, to: &Address, amount: &U256) {
        self.logs.push_transfer(from, to, amount);
    }

    fn set_balance(&mut self, address: &Address, amount: U256) -> Result<(), Fatal> {
        self.state.set_balance(address, amount, self.crypto)
    }

    fn is_created(&self, address: &Address) -> bool {
        self.state.is_created(address)
    }

    fn schedule_deletion(&mut self, address: &Address) {
        self.state.schedule_deletion(address);
    }

    fn keccak256(&self, data: &[u8]) -> B256 {
        crypto::profile_scope!(KeccakOpcode);
        self.crypto.keccak256_opcode(data)
    }

    fn log(&mut self, address: &Address, topics: &[B256], data: &[u8]) {
        self.logs.push(*address, topics, data);
    }

    fn block(&self) -> &BlockEnv<'_> {
        self.block
    }

    fn tx(&self) -> &TxEnv<'_> {
        self.tx
    }

    fn call_in_place<F: Fork>(&mut self, frame: &mut Frame<'_>) -> Option<Step> {
        let output = self.precompile_output.as_deref_mut()?;
        frames::call_in_place::<F, S, C>(frame, self.state, self.logs, self.crypto, output)
    }

    // State's copy: its address does not move with where the code and the constant land.
    fn is_empty_code(&self, code_hash: &B256) -> bool {
        self.state.is_empty_code(code_hash)
    }
}

/// Whether `address` is in the accessed addresses; the precompiles always are.
fn is_warm<'a, F: Fork, S: StateSource<'a>>(state: &State<'a, S>, address: &Address) -> bool {
    F::is_precompile(address) || state.is_account_warm(address)
}

/// Adds `address` to the accessed addresses; whether it was cold.
fn warm<'a, F: Fork, S: StateSource<'a>>(state: &mut State<'a, S>, address: &Address) -> bool {
    !F::is_precompile(address) && state.warm_account(address)
}

/// `process_transaction`, short of the receipt: runs the encoded transaction `raw`, the
/// block's transaction `index`, on `state`, its logs in `logs` (cleared first), and commits it,
/// recording its changes in the block access list at index `index + 1`.
#[allow(clippy::too_many_arguments)]
pub fn process_transaction<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    block_gas: &mut BlockGas,
    logs: &mut Logs,
    pool: &mut Pool,
    index: usize,
    raw: &[u8],
    crypto: &C,
) -> Result<Executed, TxError> {
    crypto::profile_scope!(TransactionAdmission);
    let access_index = index
        .checked_add(1)
        .and_then(|index| u32::try_from(index).ok())
        .ok_or(Fatal::Arithmetic)?;
    state.set_access_index(access_index);
    logs.clear();
    state.begin_transaction();
    let tx = transaction::decode_transaction(raw).map_err(|_| TxError::Invalid)?;
    let tx_chain_id = transaction::chain_id(&tx).map_err(|_| TxError::Invalid)?;
    if tx_chain_id.is_some_and(|id| U256::from_u64(id) != env.chain_id) {
        return Err(TxError::Invalid);
    }
    let admitted = check_transaction::<F, S, C>(state, env, block_gas, &tx, crypto)?;
    update_sender_state(state, &admitted, crypto)?;
    let (meter, halt) =
        process_top_level::<F, S, C>(state, env, &tx, &admitted, logs, pool, crypto)?;

    let state_gas_used = meter.tx_state_gas_used(admitted.state_gas_reservoir);
    let settlement = gas::settle_transaction_gas::<F>(
        admitted.gas,
        admitted.intrinsic.calldata_floor,
        &meter,
        state_gas_used,
    )
    .ok_or(Fatal::Arithmetic)?;
    disburse_gas_fees(state, env, &admitted, &settlement, crypto)?;

    let add = |total: u64, amount: u64| total.checked_add(amount).ok_or(Fatal::Arithmetic);
    block_gas.execution_gas_used =
        add(block_gas.execution_gas_used, settlement.execution_gas_used)?;
    block_gas.state_gas_used = add(block_gas.state_gas_used, settlement.state_gas_used)?;
    block_gas.blob_gas_used = add(block_gas.blob_gas_used, admitted.blob_gas)?;
    block_gas.cumulative_gas_used = add(block_gas.cumulative_gas_used, settlement.gas_used)?;
    if F::SELFDESTRUCT_BURNS {
        state.destroy_scheduled();
    } else {
        state.delete_scheduled(crypto)?;
    }
    state.commit_transaction(crypto)?;
    Ok(Executed {
        succeeded: matches!(halt, Halt::Stop | Halt::Return),
        gas_used: settlement.gas_used,
        exception: match halt {
            Halt::Exception(exception) => Some(exception),
            _ => None,
        },
    })
}

/// `SYSTEM_TRANSACTION_GAS`: a system transaction's execution gas, which no transaction gas
/// limit caps.
pub const SYSTEM_TRANSACTION_GAS: u64 = 30_000_000;

/// `SYSTEM_MAX_SSTORES_PER_CALL`: the slot sets a system transaction's state-gas reservoir
/// pays for.
const SYSTEM_MAX_SSTORES_PER_CALL: u64 = 16;

/// `process_unchecked_system_transaction`: a call from `SYSTEM_ADDRESS` to `target` with
/// `data`, no value, [`SYSTEM_TRANSACTION_GAS`] and a reservoir of 16 slot sets (none under
/// BPO2's rules, whose call also warms no address), on a transaction state of its own,
/// incorporated at the current block access index. It pays no fee, makes no receipt and adds
/// nothing to the block's gas, and the accounts it schedules for deletion are left alone, as
/// the spec leaves them. Returns whether the top frame ended without an error (`output.error
/// is None`); its output is left for [`Pool::last_output`], its logs in `logs`, which no
/// receipt takes.
pub fn process_system_transaction<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    logs: &mut Logs,
    pool: &mut Pool,
    target: &Address,
    data: &[u8],
    crypto: &C,
) -> Result<bool, TxError> {
    crypto::profile_scope!(SystemCalls);
    logs.clear();
    state.begin_transaction();
    // The top level reads a transaction's data, value, target, access list, authorizations
    // and blob hashes; a system transaction has its data and target and none of the rest.
    let call = Transaction {
        tx_type: TxType::Legacy,
        chain_id: None,
        nonce: U256::ZERO,
        max_priority_fee_per_gas: Default::default(),
        max_fee_per_gas: Default::default(),
        gas: Default::default(),
        to: Some(*target),
        value: U256::ZERO,
        data,
        access_list: CheckedList::EMPTY,
        max_fee_per_blob_gas: U256::ZERO,
        blob_versioned_hashes: CheckedList::EMPTY,
        authorizations: CheckedList::EMPTY,
        v: U256::ZERO,
        r: U256::ZERO,
        s: U256::ZERO,
        unsigned: &[],
    };
    let admitted = Admitted {
        sender: SYSTEM_ADDRESS,
        target: *target,
        gas: SYSTEM_TRANSACTION_GAS,
        effective_gas_price: env.base_fee_per_gas,
        blob_gas: 0,
        blob_gas_price: U256::ZERO,
        intrinsic: IntrinsicGas {
            execution: 0,
            calldata_floor: 0,
        },
        execution_gas_grant: SYSTEM_TRANSACTION_GAS,
        state_gas_reservoir: SYSTEM_MAX_SSTORES_PER_CALL * F::STATE_GAS_STORAGE_SET,
        system: true,
    };
    let (_, halt) = process_top_level::<F, S, C>(state, env, &call, &admitted, logs, pool, crypto)?;
    state.commit_transaction(crypto)?;
    Ok(matches!(halt, Halt::Stop | Halt::Return))
}

/// `validate_transaction(tx, sender)`: the static rules in the spec's order, then the
/// intrinsic cost and floor against the gas limit and `TX_MAX_GAS_LIMIT`. Fee fields wider
/// than 256 bits are rejected here: such a fee makes the maximum gas fee exceed any balance,
/// so the spec rejects the transaction at one check or another.
fn validate_transaction<F: Fork>(
    tx: &Transaction<'_>,
    sender: &Address,
) -> Result<(u64, IntrinsicGas), TxError> {
    if tx.nonce >= U256::from_u64(u64::MAX) {
        return Err(TxError::Invalid);
    }
    if tx.to.is_none() && tx.data.len() > F::MAX_INIT_CODE_SIZE {
        return Err(TxError::Invalid);
    }
    let gas = tx
        .gas
        .to_u256()
        .and_then(|gas| gas.to_u64())
        .filter(|gas| *gas <= F::TX_MAX_TOTAL_GAS_LIMIT)
        .ok_or(TxError::Invalid)?;
    let max_fee = tx.max_fee_per_gas.to_u256().ok_or(TxError::Invalid)?;
    let max_priority_fee = tx
        .max_priority_fee_per_gas
        .to_u256()
        .ok_or(TxError::Invalid)?;
    if tx.tx_type.has_fee_market() && max_fee < max_priority_fee {
        return Err(TxError::Invalid);
    }
    if tx.tx_type == TxType::Blob {
        let count = tx.blob_versioned_hashes.len();
        if count == 0 || count > F::BLOB_COUNT_LIMIT {
            return Err(TxError::Invalid);
        }
        if tx.blob_hashes().any(|hash| hash[0] != 0x01) {
            return Err(TxError::Invalid);
        }
    }
    if tx.tx_type == TxType::SetCode && tx.authorizations.is_empty() {
        return Err(TxError::Invalid);
    }
    let intrinsic = gas::intrinsic_cost::<F>(tx, sender);
    if intrinsic.execution > gas
        || intrinsic.calldata_floor > gas
        || intrinsic.execution > F::TX_MAX_GAS_LIMIT
        || intrinsic.calldata_floor > F::TX_MAX_GAS_LIMIT
    {
        return Err(TxError::Invalid);
    }
    Ok((gas, intrinsic))
}

/// `check_transaction`: sender recovery, static validity, then includability in the block.
fn check_transaction<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    block_gas: &BlockGas,
    tx: &Transaction<'_>,
    crypto: &C,
) -> Result<Admitted, TxError> {
    let sender = transaction::recover_sender(tx, crypto).ok_or(TxError::Invalid)?;
    let (gas, intrinsic) = validate_transaction::<F>(tx, &sender)?;

    // check_block_gas_capacity.
    let blob_gas = F::GAS_PER_BLOB.saturating_mul(tx.blob_versioned_hashes.len() as u64);
    let remaining = |used: u64| env.gas_limit.checked_sub(used).ok_or(TxError::Invalid);
    if gas.min(F::TX_MAX_GAS_LIMIT) > remaining(block_gas.execution_gas_used)?
        || gas > remaining(block_gas.state_gas_used)?
    {
        return Err(TxError::Invalid);
    }
    let blob_gas_available = F::MAX_BLOB_GAS_PER_BLOCK
        .checked_sub(block_gas.blob_gas_used)
        .ok_or(TxError::Invalid)?;
    if blob_gas > blob_gas_available {
        return Err(TxError::Invalid);
    }

    let sender_account = state.account_or_empty(&sender, crypto)?;

    // calculate_effective_gas_price; validation has checked that both fees fit.
    let max_fee = tx.max_fee_per_gas.to_u256().ok_or(TxError::Invalid)?;
    let base_fee = env.base_fee_per_gas;
    let effective_gas_price = if tx.tx_type.has_fee_market() {
        let headroom = max_fee.checked_sub(base_fee).ok_or(TxError::Invalid)?;
        let max_priority_fee = tx
            .max_priority_fee_per_gas
            .to_u256()
            .ok_or(TxError::Invalid)?;
        max_priority_fee.min(headroom).wrapping_add(base_fee)
    } else {
        if max_fee < base_fee {
            return Err(TxError::Invalid);
        }
        max_fee
    };
    let mut max_gas_fee = Wide::product_u64(max_fee, gas);

    let mut blob_gas_price = U256::ZERO;
    if tx.tx_type == TxType::Blob {
        // check_max_fee_per_blob_gas, on the block's price (`env.blob_base_fee`).
        blob_gas_price = gas::blob_gas_price_within(env.blob_base_fee, tx.max_fee_per_blob_gas)
            .ok_or(TxError::Invalid)?;
        max_gas_fee = max_gas_fee
            .checked_add(Wide::product_u64(tx.max_fee_per_blob_gas, blob_gas))
            .ok_or(TxError::Invalid)?;
    }

    if sender_account.nonce != tx.nonce {
        return Err(TxError::Invalid);
    }
    let cost = max_gas_fee
        .checked_add(Wide::from_u256(tx.value))
        .ok_or(TxError::Invalid)?;
    if Wide::from_u256(sender_account.balance) < cost {
        return Err(TxError::Invalid);
    }
    if !state.is_empty_code(&sender_account.code_hash)
        && delegation::delegated_address(state.code(&sender_account.code_hash)?).is_none()
    {
        return Err(TxError::Invalid);
    }

    let (execution_gas_grant, state_gas_reservoir) = gas::allocate_evm_gas::<F>(gas, &intrinsic);
    let target = match tx.to {
        Some(to) => to,
        None => system::contract_address(&sender, &sender_account.nonce, |data| {
            crypto.keccak256(data)
        }),
    };
    Ok(Admitted {
        sender,
        target,
        gas,
        effective_gas_price,
        blob_gas,
        blob_gas_price,
        intrinsic,
        execution_gas_grant,
        state_gas_reservoir,
        system: false,
    })
}

/// `update_sender_state`: the nonce up, the gas limit at the effective price and the blob fee
/// at the block's blob price taken from the balance.
fn update_sender_state<'a, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    admitted: &Admitted,
    crypto: &C,
) -> Result<(), Fatal> {
    let sender = &admitted.sender;
    let balance = state.account_or_empty(sender, crypto)?.balance;
    let gas_fee = Wide::product_u64(admitted.effective_gas_price, admitted.gas);
    let blob_fee = Wide::product_u64(admitted.blob_gas_price, admitted.blob_gas);
    state.increment_nonce(sender, crypto)?;
    let remaining = Wide::from_u256(balance)
        .checked_sub(gas_fee)
        .and_then(|left| left.checked_sub(blob_fee))
        .and_then(|left| left.to_u256())
        .ok_or(Fatal::Arithmetic)?;
    state.set_balance(sender, remaining, crypto)
}

/// `disburse_gas_fees`: the unused gas back to the sender, the priority fee to the coinbase,
/// the base and blob fees burned.
fn disburse_gas_fees<'a, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    admitted: &Admitted,
    settlement: &Settlement,
    crypto: &C,
) -> Result<(), Fatal> {
    let price = admitted.effective_gas_price;
    let refund = Wide::product_u64(price, settlement.gas_left)
        .to_u256()
        .ok_or(Fatal::Arithmetic)?;
    let priority_fee = price
        .checked_sub(env.base_fee_per_gas)
        .ok_or(Fatal::Arithmetic)?;
    let fee = Wide::product_u64(priority_fee, settlement.gas_used)
        .to_u256()
        .ok_or(Fatal::Arithmetic)?;
    state.create_ether(&admitted.sender, refund, crypto)?;
    state.create_ether(&env.coinbase, fee, crypto)
}

/// How the top frame's preparation ended.
enum Prepared {
    /// A call: the frame runs `code_address`'s code, `code_hash`; precompiles stay off for a
    /// delegated target. `refund` is what BPO2's authorizations refund, which stands whatever
    /// the frame does (`process_message_call`).
    Call {
        code_address: Address,
        code_hash: B256,
        disable_precompiles: bool,
        refund: i64,
    },
    /// A contract creation: the frame runs the transaction's data as initcode.
    Create,
    /// A preparation charge ran out of gas, or a creation's address is taken.
    Halt(Exception),
}

/// `process_top_level`: the frame's meter after it ran, and how it ended: `Stop`, `Return`,
/// `Revert` or an exception.
#[allow(clippy::too_many_arguments)]
fn process_top_level<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    tx: &Transaction<'_>,
    admitted: &Admitted,
    logs: &mut Logs,
    pool: &mut Pool,
    crypto: &C,
) -> Result<(GasMeter, Halt), TxError> {
    let reservoir = admitted.state_gas_reservoir;
    let mut meter = GasMeter::new(admitted.execution_gas_grant, reservoir);
    let tx_env = TxEnv {
        origin: admitted.sender,
        gas_price: admitted.effective_gas_price,
        blob_hashes: tx.blob_versioned_hashes,
        precompiles_warm: F::TOP_FRAME_CHARGES || !admitted.system,
    };
    let preparation = state.checkpoint();
    let prepared = if F::TOP_FRAME_CHARGES {
        create_evm::<F, S, C>(state, env, tx, admitted, &mut meter, crypto)?
    } else {
        prepare_message::<F, S, C>(state, env, tx, admitted, crypto)?
    };
    let mut refund = 0;
    let kind = match prepared {
        Prepared::Halt(exception) => {
            // The rollback undoes any delegations, so their committed state gas refills too.
            state.revert(preparation);
            meter.restore_state_gas_to_entry(reservoir);
            meter.forfeit_remaining_gas();
            pool.output.clear();
            return Ok((meter, Halt::Exception(exception)));
        }
        Prepared::Call {
            code_address,
            code_hash,
            disable_precompiles,
            refund: authorizations,
        } => {
            refund = authorizations;
            TopKind::Call {
                data: tx.data,
                code_address,
                code_hash,
                disable_precompiles,
            }
        }
        Prepared::Create => TopKind::Create { init_code: tx.data },
    };
    let top = TopFrame {
        caller: admitted.sender,
        target: admitted.target,
        value: tx.value,
        meter,
        kind,
    };
    let (mut meter, halt) = frames::run::<F, S, C>(state, env, &tx_env, logs, pool, crypto, top)?;
    meter.refund_counter = meter.refund_counter.saturating_add(refund);
    Ok((meter, halt))
}

/// BPO2's `prepare_message` and `process_message_call` up to `process_message`: the warm sets
/// (the sender, the precompiles, the access list with the coinbase, the target), which a system
/// transaction leaves empty; for a creation, the collision check; for a call, the target's code
/// read, then the authorizations, then the target's delegation, resolved without a charge.
fn prepare_message<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    tx: &Transaction<'_>,
    admitted: &Admitted,
    crypto: &C,
) -> Result<Prepared, TxError> {
    let target = &admitted.target;
    if !admitted.system {
        warm::<F, S>(state, &admitted.sender);
        warm::<F, S>(state, &env.coinbase);
        for access in tx.access_list() {
            warm::<F, S>(state, &access.address);
            for key in access.keys() {
                state.warm_slot(&access.address, &key);
            }
        }
        warm::<F, S>(state, target);
    }

    if tx.to.is_none() {
        // `account_deployable`.
        let account = state.account_or_empty(target, crypto)?;
        if account.nonce != U256::ZERO || account.code_hash != KECCAK_EMPTY {
            return Ok(Prepared::Halt(Exception::AddressCollision));
        }
        return Ok(Prepared::Create);
    }

    let code_hash = state.account_or_empty(target, crypto)?.code_hash;
    state.code(&code_hash)?;
    let refund = if tx.authorizations.is_empty() {
        0
    } else {
        delegation::set_delegation_refunding::<F, S, C>(state, tx, &env.chain_id, crypto)?
    };
    let code_hash = state.account_or_empty(target, crypto)?.code_hash;
    let Some(delegate) = delegation::delegated_address(state.code(&code_hash)?) else {
        return Ok(Prepared::Call {
            code_address: *target,
            code_hash,
            disable_precompiles: false,
            refund,
        });
    };
    // A system transaction's sets start empty, so even a precompile joins them here.
    if admitted.system {
        state.warm_account(&delegate);
    } else {
        warm::<F, S>(state, &delegate);
    }
    let code_hash = state.account_or_empty(&delegate, crypto)?.code_hash;
    state.code(&code_hash)?;
    Ok(Prepared::Call {
        code_address: delegate,
        code_hash,
        disable_precompiles: true,
        refund,
    })
}

/// `create_evm`: the authorizations, the warm sets, then for a call the state gas of a value
/// sent to an account that is not alive and the target's delegation, and for a creation the
/// collision check and the new account's state gas.
#[allow(clippy::too_many_arguments)]
fn create_evm<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    tx: &Transaction<'_>,
    admitted: &Admitted,
    meter: &mut GasMeter,
    crypto: &C,
) -> Result<Prepared, TxError> {
    let target = &admitted.target;
    if !tx.authorizations.is_empty() {
        let mut paid_writes: HashTable<Address, ()> =
            HashTable::with_capacity(tx.authorizations.len() + 2);
        paid_writes.insert(admitted.sender, ());
        if tx.to.is_none() || !tx.value.is_zero() {
            paid_writes.insert(*target, ());
        }
        let applied = delegation::set_delegation::<F, S, C>(
            state,
            meter,
            tx,
            &env.chain_id,
            &mut paid_writes,
            crypto,
        )?;
        if applied == Applied::OutOfGas {
            return Ok(Prepared::Halt(Exception::OutOfGas));
        }
        meter.commit_state_gas();
    }

    warm::<F, S>(state, &env.coinbase);
    warm::<F, S>(state, &admitted.sender);
    for access in tx.access_list() {
        warm::<F, S>(state, &access.address);
        for key in access.keys() {
            state.warm_slot(&access.address, &key);
        }
    }
    warm::<F, S>(state, target);

    if tx.to.is_none() {
        // `account_deployable`, then the state gas of an account absent before the
        // transaction.
        let account = state.account_or_empty(target, crypto)?;
        if account.nonce != U256::ZERO || account.code_hash != KECCAK_EMPTY {
            return Ok(Prepared::Halt(Exception::AddressCollision));
        }
        let before = state
            .pre_transaction_account(target, crypto)?
            .unwrap_or_else(|| *state.empty_account());
        if before == *state.empty_account()
            && meter.charge_state_gas(F::STATE_GAS_NEW_ACCOUNT).is_err()
        {
            return Ok(Prepared::Halt(Exception::OutOfGas));
        }
        return Ok(Prepared::Create);
    }

    // charge_value_transfer_to_non_alive_account.
    if !tx.value.is_zero()
        && !state.is_alive(target, crypto)?
        && meter.charge_state_gas(F::STATE_GAS_NEW_ACCOUNT).is_err()
    {
        return Ok(Prepared::Halt(Exception::OutOfGas));
    }

    // resolve_delegated_code_address.
    let target_code_hash = state.account_or_empty(target, crypto)?.code_hash;
    let (code_address, disable_precompiles) =
        match delegation::delegated_address(state.code(&target_code_hash)?) {
            None => (*target, false),
            Some(delegated) => {
                let cost = if is_warm::<F, S>(state, &delegated) {
                    F::GAS_WARM_ACCESS
                } else {
                    warm::<F, S>(state, &delegated);
                    F::GAS_COLD_ACCOUNT_ACCESS
                };
                if meter.charge_gas(cost).is_err() {
                    return Ok(Prepared::Halt(Exception::OutOfGas));
                }
                (delegated, true)
            }
        };
    // The frame's code is read before dispatch, a precompile's too, where the spec reads it.
    let code_hash = state.account_or_empty(&code_address, crypto)?.code_hash;
    state.code(&code_hash)?;
    Ok(Prepared::Call {
        code_address,
        code_hash,
        disable_precompiles,
        refund: 0,
    })
}

/// Capacities for an overlay that runs `tx` over a pre-state of `accounts` accounts and
/// `slots` slots: every account and slot the transaction can name or pay to touch. An account
/// is named (the sender, the coinbase, the target and its delegation, each authority and
/// access-list entry) or costs at least a cold account access out of the execution gas (a
/// CREATE's new address costs more); a new slot costs at least a cold storage access.
pub fn overlay_capacity<F: Fork>(
    tx: Option<&Transaction<'_>>,
    accounts: usize,
    slots: usize,
) -> (usize, usize) {
    let Some(tx) = tx else {
        return (accounts, slots);
    };
    let named_keys: usize = tx.access_list().map(|access| access.keys.len()).sum();
    let gas = tx
        .gas
        .to_u256()
        .and_then(|gas| gas.to_u64())
        .unwrap_or(0)
        .min(F::TX_MAX_GAS_LIMIT);
    let paid_slots = (gas / F::GAS_COLD_STORAGE_ACCESS) as usize;
    let paid_accounts = (gas / F::GAS_COLD_ACCOUNT_ACCESS) as usize;
    (
        accounts
            .saturating_add(4)
            .saturating_add(tx.authorizations.len())
            .saturating_add(tx.access_list.len())
            .saturating_add(paid_accounts),
        slots.saturating_add(named_keys).saturating_add(paid_slots),
    )
}

/// The written slots of the overlay grouped by address, each group sorted by slot: what a
/// full-state root merges over the source's slots.
pub fn sorted_storage_writes<'a, S: StateSource<'a>>(
    state: &State<'a, S>,
) -> Vec<(crate::state::SlotKey, U256)> {
    let mut writes: Vec<_> = state.storage_writes().collect();
    writes.sort_unstable_by_key(|(key, _)| *key);
    writes
}
