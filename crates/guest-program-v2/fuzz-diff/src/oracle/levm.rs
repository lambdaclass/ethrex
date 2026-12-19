//! The second subject, beside the guest's EVM: this repository's LEVM (`crates/vm/levm`), the
//! code an ethrex node executes blocks with, in process. The case becomes a block of its one
//! transaction, and the block goes only through the production entry points the blockchain
//! crate calls, with the features the node binary builds them with, so a change to any of them
//! is a change to what this executor runs, and a change to their signatures breaks its build:
//!
//! - **import** (`Blockchain::execute_block`): `validate_block_pre_execution` against a parent
//!   the header can follow, then `Evm::new_for_l1`, `Evm::execute_block` (system calls, the
//!   transaction, withdrawals, requests, the block access list) and
//!   `Evm::get_state_transitions`. The status, gas, logs, post-state and block access list
//!   reported are this path's.
//! - **build** (`blockchain/payload.rs`): `Evm::apply_system_calls` and `Evm::execute_tx`, the
//!   calls the payload builder makes for a transaction. Block import reports no halt kind and no
//!   return data, so those come from here, and the status, gas, logs and post-state must come
//!   out as the import's, or the node would build blocks it then rejects.
//! - **parallel import** (Amsterdam, `Blockchain::add_block_pipeline` with the payload's list):
//!   `Evm::execute_block_pipeline` given the block access list the import produced, which takes
//!   the parallel path that checks the list against the execution. It must accept the list and
//!   agree on the receipt, the block gas and the state it streams to the merkleizer.
//!
//! Any of these disagreeing with another is a failure of this executor, with the field named.
//! The pre-state carries the system contracts the block's request calls need, and the
//! post-state and block access list leave out what the system calls touch, as geth's do
//! (`geth.rs`).
//!
//! LEVM's enums are matched without wildcards (`halt_kind`, `status`, `rejection`,
//! `fuzzed_fork`, `fuzzed_tx_type`): a variant added to LEVM fails this crate's build until the
//! fuzzer says what it means.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

use crypto::Crypto;
use ethrex_common::InvalidBlockError;
use ethrex_common::constants::{
    DEFAULT_OMMERS_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, GAS_PER_BLOB,
};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::{
    AccountState, AccountUpdate, BlobSchedule, Block, BlockBody, BlockHeader, ChainConfig, Code,
    CodeMetadata, ELASTICITY_MULTIPLIER, Fork, ForkBlobSchedule, Receipt, Transaction, TxType,
    calc_excess_blob_gas, calculate_base_fee_per_gas,
};
use ethrex_common::validation::{
    validate_block_access_list_hash, validate_block_access_list_size, validate_block_pre_execution,
    validate_supplied_block_access_list,
};
use ethrex_common::{Address as NAddress, H256, NativeCrypto, U256 as NU256};
use ethrex_levm::errors::{ExceptionalHalt, PrecompileError};
use ethrex_levm::opcodes::is_instruction;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_vm::tracing::OpcodeTracerConfig;
use ethrex_vm::{BlockExecutionResult, Evm, EvmError, TxResult, TxStatus, VMError, VmDatabase};
use primitives::{Address, B256, U256};

use super::system_contracts::{SYSTEM_ADDRESSES, SYSTEM_CONTRACTS};
use super::{Error, Oracle};
use crate::bal::{AccountBal, Bal};
use crate::case::{
    Account, CHAIN_ID, Case, CaseFork, Env, World, block_hash, parse_address, parse_bytes,
};
use crate::diagnose::Step;
use crate::outcome::{HaltKind, Log, Outcome, Status};

pub struct Levm;

/// Why LEVM does not run a case: no parent header reaches the case's excess blob gas at its
/// base fee (EIP-7918's reserve price), so no chain has this header.
pub const UNREACHABLE_HEADER: &str = "no parent header reaches the case's excess blob gas";

/// Why LEVM does not run a case: the system contracts' entries push the block access list past
/// EIP-7928's cap for the case's block gas limit, though the transaction's own entries fit.
pub const SYSTEM_ITEMS_OVER_CAP: &str =
    "the system calls' block access list entries exceed EIP-7928's cap at this gas limit";

/// The fork the fuzzer runs for each of LEVM's, or why it runs none. Every fork the fuzzer runs
/// must be listed here, and a fork added to LEVM breaks the build until it is.
pub fn fuzzed_fork(fork: Fork) -> Result<CaseFork, &'static str> {
    match fork {
        Fork::BPO2 => Ok(CaseFork::Bpo2),
        Fork::Amsterdam => Ok(CaseFork::Amsterdam),
        Fork::Hegota | Fork::LStar => Err(
            "after Amsterdam: the pinned spec (tests-zkevm@v21.0.7) and the guest's EVM stop there",
        ),
        Fork::BPO3 | Fork::BPO4 | Fork::BPO5 => {
            Err("not scheduled by the pinned spec; same rules as BPO2 but the blob schedule")
        }
        Fork::Frontier
        | Fork::FrontierThawing
        | Fork::Homestead
        | Fork::DaoFork
        | Fork::Tangerine
        | Fork::SpuriousDragon
        | Fork::Byzantium
        | Fork::Constantinople
        | Fork::Petersburg
        | Fork::Istanbul
        | Fork::MuirGlacier
        | Fork::Berlin
        | Fork::London
        | Fork::ArrowGlacier
        | Fork::GrayGlacier
        | Fork::Paris
        | Fork::Shanghai
        | Fork::Cancun
        | Fork::Prague
        | Fork::Osaka
        | Fork::BPO1 => Err("before BPO2: the guest's EVM runs BPO2 and Amsterdam only"),
    }
}

/// The transaction type byte the generator must produce for each of LEVM's types on the forks
/// the fuzzer runs, or why it produces none. A type added to LEVM breaks the build until it is
/// listed.
pub fn fuzzed_tx_type(tx_type: TxType) -> Result<u8, &'static str> {
    match tx_type {
        TxType::Legacy => Ok(0),
        TxType::EIP2930 => Ok(1),
        TxType::EIP1559 => Ok(2),
        TxType::EIP4844 => Ok(3),
        TxType::EIP7702 => Ok(4),
        TxType::Frame => Err("EIP-8141 frame transactions activate at Hegota, after Amsterdam"),
        TxType::FeeToken | TxType::Privileged => Err("L2 only: an L1 block with one is invalid"),
    }
}

fn to_address(address: &Address) -> NAddress {
    NAddress::from_slice(&address.0)
}

fn from_address(address: &NAddress) -> Address {
    Address(address.0)
}

fn to_u256(value: &U256) -> NU256 {
    NU256::from_big_endian(&value.to_be_bytes())
}

fn from_u256(value: &NU256) -> U256 {
    U256::from_be_bytes(&value.to_big_endian())
}

fn keccak(data: &[u8]) -> [u8; 32] {
    crypto::HostCrypto.keccak256(data).0
}

/// The blob schedule of the pinned spec (`vm/gas.py`: target 14, max 21, update fraction
/// 11,684,671 in Amsterdam and BPO2 alike), the one the other executors run.
const BLOBS: ForkBlobSchedule = ForkBlobSchedule {
    target: 14,
    max: 21,
    base_fee_update_fraction: 11_684_671,
};

/// A chain with every fork up to the case's active from genesis, and none after it.
fn chain_config(fork: CaseFork) -> ChainConfig {
    ChainConfig {
        chain_id: CHAIN_ID,
        homestead_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        merge_netsplit_block: Some(0),
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        bpo1_time: Some(0),
        bpo2_time: Some(0),
        amsterdam_time: (fork == CaseFork::Amsterdam).then_some(0),
        terminal_total_difficulty: Some(NU256::zero()),
        terminal_total_difficulty_passed: true,
        blob_schedule: BlobSchedule {
            bpo1: BLOBS,
            bpo2: BLOBS,
            amsterdam: Some(BLOBS),
            ..BlobSchedule::default()
        },
        ..ChainConfig::default()
    }
}

/// The pre-state, with the system contracts, as the node's state database.
#[derive(Clone)]
struct Store {
    world: Arc<World>,
    codes: Arc<BTreeMap<[u8; 32], Vec<u8>>>,
    config: Arc<ChainConfig>,
}

impl Store {
    fn new(case: &Case) -> Self {
        let mut world = case.pre.clone();
        world.extend(system_contracts());
        let codes = world
            .values()
            .map(|account| (keccak(&account.code), account.code.clone()))
            .collect();
        Self {
            world: Arc::new(world),
            codes: Arc::new(codes),
            config: Arc::new(chain_config(case.fork)),
        }
    }

    fn code(&self, code_hash: H256) -> Result<&[u8], EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(&[]);
        }
        self.codes
            .get(&code_hash.0)
            .map(Vec::as_slice)
            .ok_or_else(|| EvmError::DB(format!("no code {code_hash:#x}")))
    }
}

impl VmDatabase for Store {
    fn get_account_state(&self, address: NAddress) -> Result<Option<AccountState>, EvmError> {
        Ok(self
            .world
            .get(&from_address(&address))
            .map(|account| AccountState {
                nonce: account.nonce,
                balance: to_u256(&account.balance),
                // LEVM only asks whether the account has storage (`has_storage`).
                storage_root: if account.storage.is_empty() {
                    *EMPTY_TRIE_HASH
                } else {
                    H256::repeat_byte(0x5a)
                },
                code_hash: H256(keccak(&account.code)),
            }))
    }

    fn get_storage_slot(&self, address: NAddress, key: H256) -> Result<Option<NU256>, EvmError> {
        Ok(self
            .world
            .get(&from_address(&address))
            .and_then(|account| account.storage.get(&B256(key.0)))
            .map(to_u256))
    }

    fn get_block_hash(&self, number: u64) -> Result<H256, EvmError> {
        Ok(H256(block_hash(number).0))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(*self.config)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        let code = self.code(code_hash)?;
        Ok(Code::from_bytecode(code.to_vec().into(), &NativeCrypto))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        Ok(CodeMetadata {
            length: self.code(code_hash)?.len() as u64,
        })
    }
}

fn system_contracts() -> Vec<(Address, Account)> {
    SYSTEM_CONTRACTS
        .iter()
        .filter_map(|(address, code)| {
            Some((
                parse_address(address)?,
                Account {
                    nonce: 1,
                    code: parse_bytes(code)?,
                    ..Account::default()
                },
            ))
        })
        .collect()
}

/// The accounts only the block's system calls touch, left out of the post-state and the list.
fn ignored() -> Vec<Address> {
    SYSTEM_CONTRACTS
        .iter()
        .map(|(address, _)| *address)
        .chain(SYSTEM_ADDRESSES)
        .filter_map(parse_address)
        .collect()
}

/// The node's base fee for a child of a parent with the case's gas limit (`check_gas_limit`
/// then holds), `fee` and `used` gas.
fn child_fee(gas_limit: u64, used: u64, fee: u64) -> Option<u64> {
    calculate_base_fee_per_gas(gas_limit, gas_limit, used, fee, ELASTICITY_MULTIPLIER)
}

/// The gas a parent with base fee `fee` must use for the node to give its child `child`, if any
/// amount does: the fee is monotone in the gas used, so a binary search finds the least amount
/// that reaches `child`.
fn gas_for_fee(gas_limit: u64, fee: u64, child: u64) -> Option<u64> {
    let (mut low, mut high) = (0, gas_limit);
    while low < high {
        let middle = low + (high - low) / 2;
        if child_fee(gas_limit, middle, fee)? < child {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    (child_fee(gas_limit, low, fee)? == child).then_some(low)
}

/// The least `fee` for which `reaches(fee)` holds, `reaches` monotone over `0..=bound`.
fn least(bound: u64, reaches: impl Fn(u64) -> bool) -> Option<u64> {
    let (mut low, mut high) = (0, bound);
    if !reaches(high) {
        return None;
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if reaches(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Some(low)
}

/// A parent the case's header can follow, for `validate_block_pre_execution`: the same gas
/// limit, the block and second before, and a base fee, gas used, excess blob gas and blob gas
/// used from which the node's own `calculate_base_fee_per_gas` and `calc_excess_blob_gas` give
/// the case's base fee and excess blob gas.
///
/// The parent's base fee matters to the blob gas: EIP-7918 updates the excess one way when the
/// parent's execution base fee prices blobs over their reserve, and another below it. So the
/// search covers the extremes of the parent fees that can lead to the case's (the least, reached
/// by a full parent, and the greatest, by an empty one) and the case's own, each with the
/// parent gas used that gives the case's fee, and every blob count a parent can carry under both
/// of EIP-7918's updates. `None` when no parent gives the case's header: no chain has it.
fn parent(env: &Env, config: &ChainConfig) -> Option<BlockHeader> {
    let schedule = config.get_fork_blob_schedule(env.timestamp)?;
    let fork = config.fork(env.timestamp);
    let gas_per_blob = u64::from(GAS_PER_BLOB);
    let target = u64::from(schedule.target) * gas_per_blob;
    let max = u64::from(schedule.max) * gas_per_blob;
    let excess = env.excess_blob_gas;
    let (limit, child) = (env.gas_limit, env.base_fee);
    let bound = child.saturating_mul(2).saturating_add(16);
    let lowest = least(bound, |fee| {
        child_fee(limit, limit, fee).is_some_and(|fee| fee >= child)
    });
    // The greatest fee an empty parent still lowers to the case's fee or under.
    let highest = least(bound, |fee| {
        child_fee(limit, 0, fee).is_none_or(|fee| fee > child)
    })
    .and_then(|fee| fee.checked_sub(1));
    let mut fees: Vec<u64> = [Some(child), lowest, highest]
        .into_iter()
        .flatten()
        .flat_map(|fee| fee.saturating_sub(2)..=fee.saturating_add(2))
        .collect();
    fees.sort_unstable();
    fees.dedup();
    let parents = fees.into_iter().filter_map(|fee| {
        let used = gas_for_fee(limit, fee, child)?;
        Some((fee, used))
    });
    for (fee, used) in parents {
        for blobs in 0..=u64::from(schedule.max) {
            let blob_gas = blobs * gas_per_blob;
            // (parent excess) under EIP-7918's reserve-price update, under the plain one, and
            // from nothing (an excess that the plain update floors at zero).
            let candidates = [
                excess.checked_sub(blob_gas * (max - target) / max),
                (excess + target).checked_sub(blob_gas),
                (excess == 0).then_some(0),
            ];
            for parent_excess in candidates.into_iter().flatten() {
                let parent = BlockHeader {
                    ommers_hash: *DEFAULT_OMMERS_HASH,
                    number: env.number.checked_sub(1)?,
                    timestamp: env.timestamp.checked_sub(1)?,
                    gas_limit: limit,
                    gas_used: used,
                    base_fee_per_gas: Some(fee),
                    excess_blob_gas: Some(parent_excess),
                    blob_gas_used: Some(blob_gas),
                    ..BlockHeader::default()
                };
                if calc_excess_blob_gas(&parent, schedule, fork) == Some(excess) {
                    return Some(parent);
                }
            }
        }
    }
    None
}

/// The block of the case's one transaction, its header the case's environment over `parent`.
fn block(case: &Case, parent: &BlockHeader, tx: Transaction) -> Block {
    let env = &case.env;
    let blob_gas_used = tx.blob_versioned_hashes().len() as u64 * u64::from(GAS_PER_BLOB);
    let amsterdam = case.fork == CaseFork::Amsterdam;
    let header = BlockHeader {
        parent_hash: parent.hash(),
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: to_address(&env.coinbase),
        number: env.number,
        gas_limit: env.gas_limit,
        timestamp: env.timestamp,
        prev_randao: H256(env.prev_randao.0),
        base_fee_per_gas: Some(env.base_fee),
        withdrawals_root: Some(H256::zero()),
        blob_gas_used: Some(blob_gas_used),
        excess_blob_gas: Some(env.excess_blob_gas),
        parent_beacon_block_root: Some(H256::zero()),
        requests_hash: Some(H256::zero()),
        block_access_list_hash: amsterdam.then(H256::zero),
        slot_number: amsterdam.then_some(env.slot_number),
        ..BlockHeader::default()
    };
    let body = BlockBody {
        transactions: vec![tx],
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    Block::new(header, body)
}

/// What one path reports.
struct Run {
    status: Status,
    /// The receipt as the path produced it: its success bit, cumulative gas and logs are
    /// reported from here, not rebuilt.
    receipt: Receipt,
    /// The block's gas as the path accounts it: the import's own `block_gas_used` (what
    /// `validate_gas_used` checks against the header), the builder's `max(regular, state)`.
    block_gas: u64,
    /// The transaction's pre-refund gas and its state-gas share, per the gas breakdown.
    gas_used: u64,
    state_gas: u64,
    updates: Vec<AccountUpdate>,
    bal: Option<BlockAccessList>,
    output: Option<Vec<u8>>,
}

fn logs(receipt: &Receipt) -> Vec<Log> {
    receipt
        .logs
        .iter()
        .map(|log| Log {
            address: from_address(&log.address),
            topics: log.topics.iter().map(|topic| B256(topic.0)).collect(),
            data: log.data.to_vec(),
        })
        .collect()
}

/// `Err(None)` is a rejected block; `Err(Some(_))` a failure of the executor.
type PathResult = Result<Run, Option<String>>;

/// Whether `error` rejects the block (`None`) or is a failure of the executor.
fn rejection(path: &str, error: EvmError) -> Option<String> {
    match error {
        EvmError::Transaction(_) => None,
        EvmError::Header(_)
        | EvmError::DB(_)
        | EvmError::Internal(_)
        | EvmError::MissingState(_)
        | EvmError::Precompile(_)
        | EvmError::InvalidEVM(_)
        | EvmError::Custom(_)
        | EvmError::InvalidDepositRequest
        | EvmError::SystemContractCallFailed(_) => Some(format!("{path}: {error}")),
    }
}

/// `Blockchain::execute_block`'s execution.
fn import(case: &Case, block: &Block) -> PathResult {
    let mut vm = Evm::new_for_l1(Store::new(case), Arc::new(NativeCrypto));
    let (result, bal) = vm
        .execute_block(block)
        .map_err(|error| rejection("import", error))?;
    let updates = vm
        .get_state_transitions()
        .map_err(|error| Some(format!("import: state transitions: {error}")))?;
    let [receipt] = result.receipts.as_slice() else {
        return Err(Some(format!("import: {} receipts", result.receipts.len())));
    };
    let [breakdown] = result.tx_gas_breakdowns.as_slice() else {
        return Err(Some("import: no gas breakdown".into()));
    };
    // The receipt's success bit is what the block commits to; the breakdown only tells a
    // revert from a halt, and must say the same about success.
    let status = match (receipt.succeeded, breakdown.status) {
        (true, TxStatus::Success) => Status::Success,
        (false, TxStatus::Revert) => Status::Revert,
        // Block import does not say which halt: the build path does.
        (false, TxStatus::Halt) => Status::Failed,
        (true, TxStatus::Revert | TxStatus::Halt) | (false, TxStatus::Success) => {
            return Err(Some(format!(
                "import: the receipt's success bit is {}, the gas breakdown says {:?}",
                receipt.succeeded, breakdown.status
            )));
        }
    };
    Ok(Run {
        status,
        receipt: receipt.clone(),
        block_gas: result.block_gas_used,
        gas_used: breakdown.gas_used,
        state_gas: breakdown.state_gas_used,
        updates,
        bal,
        output: None,
    })
}

/// LEVM's halt as the spec's class. `target` is the transaction's recipient: a precompile
/// failure of the top frame is the failure of the precompile there.
fn halt_kind(halt: &ExceptionalHalt, target: Option<&Address>) -> HaltKind {
    let named = || HaltKind::Other(format!("{halt:?}"));
    match halt {
        ExceptionalHalt::Precompile(PrecompileError::NotEnoughGas) => HaltKind::OutOfGas,
        ExceptionalHalt::Precompile(
            PrecompileError::ParsingInputError
            | PrecompileError::InvalidPoint
            | PrecompileError::PointNotInSubgroup
            | PrecompileError::BLS12381G1PointNotInCurve
            | PrecompileError::BLS12381G2PointNotInCurve
            | PrecompileError::ModExpBaseTooLarge
            | PrecompileError::ModExpExpTooLarge
            | PrecompileError::ModExpModulusTooLarge
            | PrecompileError::CoordinateExceedsFieldModulus
            | PrecompileError::ExecuteValidationFailed
            | PrecompileError::ExecuteInvalidInput,
        ) => target
            .and_then(HaltKind::of_precompile_failure)
            .unwrap_or_else(named),
        ExceptionalHalt::StackUnderflow => HaltKind::StackUnderflow,
        ExceptionalHalt::StackOverflow => HaltKind::StackOverflow,
        ExceptionalHalt::InvalidJump => HaltKind::InvalidJumpDest,
        ExceptionalHalt::OpcodeNotAllowedInStaticContext => HaltKind::WriteInStaticContext,
        ExceptionalHalt::InvalidOpcode => HaltKind::InvalidOpcode,
        ExceptionalHalt::OutOfGas => HaltKind::OutOfGas,
        ExceptionalHalt::InvalidContractPrefix => HaltKind::InvalidContractPrefix,
        ExceptionalHalt::AddressAlreadyOccupied => HaltKind::AddressCollision,
        // The spec raises OutOfGasError for a deployed code past MAX_CODE_SIZE
        // (vm/interpreter.py process_create).
        ExceptionalHalt::ContractOutputTooBig => HaltKind::OutOfGas,
        // Names of LEVM's own, which exclusions translate where the spec's class is known.
        ExceptionalHalt::VeryLargeNumber | ExceptionalHalt::OutOfBounds => named(),
    }
}

/// A transaction's result as a status.
fn status(result: &TxResult, target: Option<&Address>) -> Status {
    match result {
        TxResult::Success => Status::Success,
        TxResult::Revert(VMError::RevertOpcode) => Status::Revert,
        TxResult::Revert(VMError::ExceptionalHalt(halt)) => Status::Halt(halt_kind(halt, target)),
        TxResult::Revert(error @ (VMError::Internal(_) | VMError::TxValidation(_))) => {
            Status::Halt(HaltKind::Other(format!("{error:?}")))
        }
    }
}

/// The payload builder's calls for a transaction (`payload.rs`): the block's system calls,
/// then `Evm::execute_tx`.
fn build(case: &Case, block: &Block) -> PathResult {
    let tx = &block.body.transactions[0];
    let sender = tx.sender(&NativeCrypto).map_err(|_| None::<String>)?;
    let mut vm = Evm::new_for_l1(Store::new(case), Arc::new(NativeCrypto));
    vm.apply_system_calls(&block.header)
        .map_err(|error| Some(format!("build: system calls: {error}")))?;
    let mut cumulative = 0;
    let (receipt, report) = vm
        .execute_tx(tx, &block.header, &mut cumulative, sender)
        .map_err(|error| rejection("build", error))?;
    let updates = vm
        .get_state_transitions()
        .map_err(|error| Some(format!("build: state transitions: {error}")))?;
    let status = status(&report.result, case.tx.to.as_ref());
    if receipt.succeeded != (status == Status::Success) {
        return Err(Some(format!(
            "build: the receipt's success bit is {}, the transaction's result {status}",
            receipt.succeeded
        )));
    }
    // `apply_plain_transaction`'s accounting: EIP-8037's max of the two dimensions, which is
    // the transaction's gas before Amsterdam (no state gas).
    let regular = report.gas_used.saturating_sub(report.state_gas_used);
    Ok(Run {
        status,
        block_gas: regular.max(report.state_gas_used),
        receipt,
        gas_used: report.gas_used,
        state_gas: report.state_gas_used,
        updates,
        bal: None,
        output: Some(report.output.to_vec()),
    })
}

/// `add_block_pipeline` on an Amsterdam block that carries its list: the parallel path, given
/// the list the import produced. It must accept it; its result and the account updates it
/// streams to the merkleizer are returned.
fn parallel(
    case: &Case,
    block: &Block,
    bal: &BlockAccessList,
) -> Result<(BlockExecutionResult, Vec<AccountUpdate>), String> {
    let mut vm = Evm::new_for_l1(Store::new(case), Arc::new(NativeCrypto));
    let (sender, receiver) = mpsc::channel();
    let queue = AtomicUsize::new(0);
    let (result, _) = vm
        .execute_block_pipeline(
            block,
            Some(sender),
            &queue,
            Some(Arc::new(bal.clone())),
            true,
            None,
        )
        .map_err(|error| format!("parallel import rejects the import's own list: {error}"))?;
    let updates = receiver.try_iter().flatten().collect();
    Ok((result, updates))
}

/// The pre-state with `updates` applied as the node's store applies them: an account's code is
/// the one its info's code hash names (an update may change the hash and carry no code, as one
/// that clears a delegation does), its bytes from the update or any code seen before.
fn post(pre: &World, updates: &[AccountUpdate], ignore: &[Address]) -> Result<World, String> {
    let mut post = pre.clone();
    let mut codes: BTreeMap<[u8; 32], Vec<u8>> = pre
        .values()
        .map(|account| (keccak(&account.code), account.code.clone()))
        .collect();
    codes.insert(keccak(&[]), Vec::new());
    for update in updates {
        let address = from_address(&update.address);
        if update.removed {
            post.remove(&address);
            continue;
        }
        let account = post.entry(address).or_default();
        if update.removed_storage {
            account.storage.clear();
        }
        if let Some(code) = &update.code {
            account.code = code.code().to_vec();
            codes.insert(keccak(&account.code), account.code.clone());
        }
        if let Some(info) = &update.info {
            account.nonce = info.nonce;
            account.balance = from_u256(&info.balance);
            if keccak(&account.code) != info.code_hash.0 {
                account.code = codes
                    .get(&info.code_hash.0)
                    .cloned()
                    .ok_or_else(|| format!("no code for {:#x}", info.code_hash))?;
            }
        }
        for (key, value) in &update.added_storage {
            if value.is_zero() {
                account.storage.remove(&B256(key.0));
            } else {
                account.storage.insert(B256(key.0), from_u256(value));
            }
        }
    }
    for address in ignore {
        post.remove(address);
    }
    Ok(post)
}

/// The list in its own order, so `bal::compare` sees any departure from EIP-7928's order.
fn bal(list: &BlockAccessList, ignore: &[Address]) -> Bal {
    Bal {
        accounts: list
            .accounts()
            .iter()
            .map(|account| {
                (
                    from_address(&account.address),
                    AccountBal {
                        storage_changes: account
                            .storage_changes
                            .iter()
                            .map(|slot| {
                                (
                                    from_u256(&slot.slot),
                                    slot.slot_changes
                                        .iter()
                                        .map(|change| {
                                            (
                                                change.block_access_index,
                                                from_u256(&change.post_value),
                                            )
                                        })
                                        .collect(),
                                )
                            })
                            .collect(),
                        storage_reads: account.storage_reads.iter().map(from_u256).collect(),
                        balance_changes: account
                            .balance_changes
                            .iter()
                            .map(|change| {
                                (change.block_access_index, from_u256(&change.post_balance))
                            })
                            .collect(),
                        nonce_changes: account
                            .nonce_changes
                            .iter()
                            .map(|change| (change.block_access_index, change.post_nonce))
                            .collect(),
                        code_changes: account
                            .code_changes
                            .iter()
                            .map(|change| (change.block_access_index, change.new_code.to_vec()))
                            .collect(),
                    },
                )
            })
            .collect(),
    }
    .without(ignore)
}

/// The report of one path as an outcome: the receipt's gas and logs and the path's own block
/// gas, with the two dimensions from the gas breakdown.
fn outcome(case: &Case, run: &Run, ignore: &[Address]) -> Result<Outcome, Error> {
    Ok(Outcome {
        status: run.status.clone(),
        gas_used: run.receipt.cumulative_gas_used,
        block_regular_gas: Some(run.gas_used.saturating_sub(run.state_gas)),
        block_state_gas: Some(run.state_gas),
        block_gas: run.block_gas,
        output: run.output.clone(),
        logs: logs(&run.receipt),
        post: post(&case.pre, &run.updates, ignore).map_err(Error::Failed)?,
        bal: run.bal.as_ref().map(|list| bal(list, ignore)),
    })
}

/// The list as a peer receives it with the block: the import's list encoded and decoded by
/// the node's own RLP, which keeps the order it was sent in. It must pass the checks the node
/// runs on a list it is handed (`validate_supplied_block_access_list`: canonical order, code
/// sizes, the commitment) and on the list it computes (`validate_block_access_list_hash`:
/// indices, size, the header's hash), with the header committing to the import's list.
fn received(
    block: &Block,
    config: &ChainConfig,
    list: &BlockAccessList,
) -> Result<BlockAccessList, String> {
    let commitment = list.compute_hash(&NativeCrypto);
    let received = BlockAccessList::decode(&list.encode_to_vec())
        .map_err(|error| format!("the import's block access list does not decode: {error}"))?;
    validate_supplied_block_access_list(&received, Some(commitment), &NativeCrypto)
        .map_err(|error| format!("the import's block access list as received: {error}"))?;
    let mut header = block.header.clone();
    header.block_access_list_hash = Some(commitment);
    validate_block_access_list_hash(
        &header,
        config,
        &received,
        block.body.transactions.len(),
        &NativeCrypto,
    )
    .map_err(|error| format!("the import's block access list: {error}"))?;
    Ok(received)
}

/// The items the block's system calls put on the system accounts' entries, from the same
/// block without its transaction.
fn system_items(case: &Case, block: &Block, ignore: &[Address]) -> Result<u64, String> {
    let mut empty = block.clone();
    empty.body.transactions.clear();
    empty.header.blob_gas_used = Some(0);
    let mut vm = Evm::new_for_l1(Store::new(case), Arc::new(NativeCrypto));
    let (_, list) = vm
        .execute_block(&empty)
        .map_err(|error| format!("the block without its transaction: {error}"))?;
    let list = list.ok_or("the block without its transaction has no block access list")?;
    Ok(BlockAccessList::from_accounts(
        list.accounts()
            .iter()
            .filter(|account| ignore.contains(&from_address(&account.address)))
            .cloned()
            .collect(),
    )
    .item_count())
}

impl Oracle for Levm {
    fn name(&self) -> &'static str {
        "levm"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        let rejected = || Ok(Outcome::rejected(&case.pre));
        let config = chain_config(case.fork);
        let Some(parent) = parent(&case.env, &config) else {
            return Err(Error::Unsupported(UNREACHABLE_HEADER.into()));
        };
        let Ok(tx) = Transaction::decode_canonical(&case.tx.encode()) else {
            return rejected();
        };
        let block = block(case, &parent, tx);
        match validate_block_pre_execution(&block, &parent, &config, ELASTICITY_MULTIPLIER) {
            Ok(()) => {}
            // The header is the harness's: the node refusing it is a harness bug, not a verdict.
            Err(InvalidBlockError::InvalidHeader(error)) => {
                return Err(Error::Failed(format!("the harness's header: {error}")));
            }
            Err(_) => return rejected(),
        }
        let ignore = ignored();
        let (imported, built) = match (import(case, &block), build(case, &block)) {
            (Err(None), Err(None)) => return rejected(),
            (Err(Some(error)), _) | (_, Err(Some(error))) => return Err(Error::Failed(error)),
            (Ok(_), Err(None)) => {
                return Err(Error::Failed(
                    "the import runs the transaction, the builder rejects it".into(),
                ));
            }
            (Err(None), Ok(_)) => {
                return Err(Error::Failed(
                    "the builder runs the transaction, the import rejects the block".into(),
                ));
            }
            (Ok(imported), Ok(built)) => (imported, built),
        };
        let mut reported = outcome(case, &imported, &ignore)?;
        let from_builder = outcome(case, &built, &ignore)?;
        if let Some(difference) = crate::outcome::compare(&reported, &from_builder).first() {
            return Err(Error::Failed(format!(
                "build and import differ on {}: import {} build {}",
                difference.field, difference.left, difference.right
            )));
        }
        if imported.status == Status::Failed && !matches!(built.status, Status::Halt(_)) {
            return Err(Error::Failed(format!(
                "the import halts, the builder reports {}",
                built.status
            )));
        }
        reported.status = built.status;
        reported.output = built.output;
        let amsterdam = case.fork == CaseFork::Amsterdam;
        let list = match (amsterdam, &imported.bal) {
            (true, Some(list)) => list,
            (false, None) => return Ok(reported),
            (true, None) => {
                return Err(Error::Failed(
                    "the Amsterdam import produced no block access list".into(),
                ));
            }
            (false, Some(_)) => {
                return Err(Error::Failed(
                    "the import produced a block access list before Amsterdam".into(),
                ));
            }
        };
        // `Blockchain::execute_block` checks the list's size after execution
        // (`validate_block_access_list_hash`). The system contracts' entries are the
        // harness's, not the case's: when the case's own entries fit the gas limit and the
        // system calls add exactly what they add to the same block without the transaction,
        // no real chain has the case. Anything more on a system account is not excused.
        if validate_block_access_list_size(&block.header, &config, list).is_err() {
            let (own, system): (Vec<_>, Vec<_>) = list
                .accounts()
                .iter()
                .cloned()
                .partition(|account| !ignore.contains(&from_address(&account.address)));
            let own = BlockAccessList::from_accounts(own);
            let system = BlockAccessList::from_accounts(system).item_count();
            if validate_block_access_list_size(&block.header, &config, &own).is_ok()
                && system == system_items(case, &block, &ignore).map_err(Error::Failed)?
            {
                return Err(Error::Unsupported(SYSTEM_ITEMS_OVER_CAP.into()));
            }
            return rejected();
        }
        let list = received(&block, &config, list).map_err(Error::Failed)?;
        reported.bal = Some(bal(&list, &ignore));
        let (result, updates) = parallel(case, &block, &list).map_err(Error::Failed)?;
        if result.receipts != [imported.receipt.clone()]
            || result.block_gas_used != imported.block_gas
        {
            return Err(Error::Failed(format!(
                "parallel import differs: receipts {:?} block gas {}, the import's {:?} and {}",
                result.receipts, result.block_gas_used, imported.receipt, imported.block_gas
            )));
        }
        let mut parallel_report = reported.clone();
        parallel_report.post = post(&case.pre, &updates, &ignore).map_err(Error::Failed)?;
        if let Some(difference) = crate::outcome::compare(&reported, &parallel_report).first() {
            return Err(Error::Failed(format!(
                "parallel import's state differs from the import's on {}: {} vs {}",
                difference.field, difference.left, difference.right
            )));
        }
        Ok(reported)
    }
}

/// LEVM's opcode (EIP-3155) trace of the case's transaction, through the node's
/// `debug_traceBlock` entry point (`Evm::trace_block_opcodes`), on the block `run` imports.
/// `None` when LEVM does not run the case (`UNREACHABLE_HEADER`) or the node rejects its
/// transaction.
pub fn trace(case: &Case) -> Result<Option<Vec<Step>>, String> {
    let config = chain_config(case.fork);
    let Some(parent) = parent(&case.env, &config) else {
        return Ok(None);
    };
    let Ok(tx) = Transaction::decode_canonical(&case.tx.encode()) else {
        return Ok(None);
    };
    let block = block(case, &parent, tx);
    if validate_block_pre_execution(&block, &parent, &config, ELASTICITY_MULTIPLIER).is_err() {
        return Ok(None);
    }
    let mut vm = Evm::new_for_l1(Store::new(case), Arc::new(NativeCrypto));
    let cfg = OpcodeTracerConfig {
        disable_stack: true,
        disable_storage: true,
        ..OpcodeTracerConfig::default()
    };
    let traces = match vm.trace_block_opcodes(&block, cfg) {
        Ok(traces) => traces,
        Err(error) => return rejection("trace", error).map_or(Ok(None), Err),
    };
    let [(_, trace)] = traces.as_slice() else {
        return Err(format!("trace: {} transactions traced", traces.len()));
    };
    Ok(Some(
        trace
            .steps
            .iter()
            .map(|step| Step {
                pc: step.pc,
                op: step.op,
                depth: u64::from(step.depth),
                gas_cost: step.gas_cost,
            })
            .collect(),
    ))
}

/// LEVM's forks from Paris on, in the order the node schedules them: each fork's activation
/// set one second after the one before, read back through `ChainConfig::fork`. The last is the
/// latest fork LEVM has.
pub fn levm_forks() -> Vec<Fork> {
    let config = ChainConfig {
        shanghai_time: Some(1),
        cancun_time: Some(2),
        prague_time: Some(3),
        osaka_time: Some(4),
        bpo1_time: Some(5),
        bpo2_time: Some(6),
        bpo3_time: Some(7),
        bpo4_time: Some(8),
        bpo5_time: Some(9),
        amsterdam_time: Some(10),
        hegota_time: Some(11),
        lstar_time: Some(12),
        ..chain_config(CaseFork::Bpo2)
    };
    let mut forks: Vec<Fork> = Vec::new();
    let mut time = 0;
    loop {
        let fork = config.fork(time);
        if forks.last() != Some(&fork) {
            forks.push(fork);
        }
        match config.next_fork(time) {
            Some(_) => time += 1,
            None => break,
        }
    }
    forks
}

/// The instructions LEVM's table enables under `fork` (`ethrex_levm::opcodes::is_instruction`).
pub fn instructions(fork: Fork) -> BTreeSet<u8> {
    (0..=u8::MAX)
        .filter(|&byte| is_instruction(fork, byte))
        .collect()
}

/// The instructions LEVM has that the fuzzer does not run, each with why: the forks they come
/// in are past the last one the guest's EVM and the pinned spec implement. The coverage test
/// requires this to be exactly what LEVM's latest fork enables beyond the covered ones, so an
/// instruction LEVM adds fails it until the generator runs it or it is listed here, and an
/// entry LEVM drops fails it too.
pub const NOT_FUZZED: [(u8, &str); 6] = [
    (0xaa, HEGOTA_FRAMES),
    (0xb0, HEGOTA_FRAMES),
    (0xb1, HEGOTA_FRAMES),
    (0xb2, HEGOTA_FRAMES),
    (0xb3, HEGOTA_FRAMES),
    (0xb4, HEGOTA_FRAMES),
];

const HEGOTA_FRAMES: &str = "EIP-8141 frame transaction instruction (APPROVE, TXPARAM, \
    FRAMEDATALOAD, FRAMEDATACOPY, FRAMEPARAM, SIGPARAM): Hegota, after Amsterdam, where the \
    guest's EVM and the pinned spec (tests-zkevm@v21.0.7) stop";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate::{Target, generate_for};
    use ethrex_common::types::TIMESTAMP_SCHEDULED_FORKS;

    #[test]
    fn levm_s_forks_run_from_paris_to_its_latest() {
        let forks = levm_forks();
        assert_eq!(forks.first(), Some(&Fork::Paris));
        assert!(forks.contains(&Fork::BPO2) && forks.contains(&Fork::Amsterdam));
        assert!(forks.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(forks.last(), Some(&Fork::LStar));
        // `next_fork` walks this schedule: it names every fork after Paris, so none that LEVM
        // runs is missing from it.
        assert_eq!(forks[1..], TIMESTAMP_SCHEDULED_FORKS);
    }

    /// Every instruction LEVM's table enables under each fork the fuzzer runs is executed, and
    /// every transaction type LEVM has that the fuzzer runs (`fuzzed_tx_type`) is accepted, in
    /// the generated cases. Executed means LEVM's own tracer saw the instruction run in a
    /// transaction the node accepted: code that is never reached, or a transaction that is
    /// rejected, counts for nothing. Over every fork LEVM has, its latest included, what the
    /// table enables beyond what is covered must be exactly `NOT_FUZZED`, and every type
    /// `fuzzed_tx_type` turns away says why. The lists come from LEVM, so an instruction, a
    /// type or a fork added to it fails this test, or the build, until the fuzzer covers it
    /// or says why not.
    #[test]
    fn the_generator_covers_every_instruction_and_transaction_type_levm_runs() {
        const CASES_PER_TARGET: u64 = 1_000;
        let forks = levm_forks();
        let fuzzed: Vec<(Fork, CaseFork)> = forks
            .iter()
            .filter_map(|&fork| Some((fork, fuzzed_fork(fork).ok()?)))
            .collect();
        assert!(!fuzzed.is_empty());
        let wanted_types: BTreeSet<u8> = (0..=u8::MAX)
            .filter_map(TxType::from_u8)
            .filter_map(|tx_type| fuzzed_tx_type(tx_type).ok())
            .collect();
        let mut covered = BTreeSet::new();
        for &(fork, case_fork) in &fuzzed {
            let enabled = instructions(fork);
            let mut executed = BTreeSet::new();
            let mut types = BTreeSet::new();
            for target in Target::ALL {
                for index in 0..CASES_PER_TARGET {
                    let case = generate_for(target, case_fork, 1, index);
                    let steps = trace(&case)
                        .unwrap_or_else(|error| panic!("{} {index}: {error}", target.name()));
                    let Some(steps) = steps else { continue };
                    types.insert(case.tx.tx_type);
                    executed.extend(steps.iter().map(|step| step.op));
                }
            }
            let missing: Vec<String> = enabled
                .difference(&executed)
                .map(|op| format!("{op:#04x}"))
                .collect();
            assert!(
                missing.is_empty(),
                "{fork:?}: LEVM enables instructions no accepted generated transaction executes: {}",
                missing.join(" ")
            );
            let missing: Vec<&u8> = wanted_types.difference(&types).collect();
            assert!(
                missing.is_empty(),
                "{fork:?}: transaction types LEVM runs that no generated transaction it accepts \
                 has: {missing:?}"
            );
            covered.extend(enabled.intersection(&executed).copied());
        }
        let not_fuzzed: BTreeSet<u8> = NOT_FUZZED.iter().map(|(op, _)| *op).collect();
        for &fork in &forks {
            let uncovered: BTreeSet<u8> =
                instructions(fork).difference(&covered).copied().collect();
            let acknowledged: BTreeSet<u8> = not_fuzzed
                .iter()
                .copied()
                .filter(|&op| is_instruction(fork, op))
                .collect();
            assert_eq!(
                uncovered, acknowledged,
                "{fork:?}: the instructions LEVM enables that the fuzzer does not cover are not \
                 the ones NOT_FUZZED lists"
            );
        }
        let latest = *forks.last().unwrap();
        assert!(
            not_fuzzed.iter().all(|&op| is_instruction(latest, op)),
            "NOT_FUZZED lists an instruction LEVM's latest fork ({latest:?}) does not have"
        );
        for tx_type in (0..=u8::MAX).filter_map(TxType::from_u8) {
            if let Err(why) = fuzzed_tx_type(tx_type) {
                assert!(!why.is_empty(), "{tx_type:?}");
            }
        }
    }

    /// Example: a child at base fee 17 with one blob's excess follows a parent at fee
    /// 16 that used its blob target and a little more than its gas target.
    #[test]
    fn a_parent_with_another_base_fee_reaches_the_case_s_header() {
        let mut case = crate::case::call_case(&[0x00], 0);
        case.env.base_fee = 17;
        case.env.excess_blob_gas = u64::from(GAS_PER_BLOB);
        let config = chain_config(case.fork);
        let parent = parent(&case.env, &config).expect("a parent");
        assert_eq!(
            child_fee(
                case.env.gas_limit,
                parent.gas_used,
                parent.base_fee_per_gas.unwrap()
            ),
            Some(17)
        );
    }

    /// The forks the fuzzer runs are the ones `CaseFork` has.
    #[test]
    fn the_fuzzed_forks_are_the_case_forks() {
        assert_eq!(fuzzed_fork(Fork::BPO2), Ok(CaseFork::Bpo2));
        assert_eq!(fuzzed_fork(Fork::Amsterdam), Ok(CaseFork::Amsterdam));
        assert!(fuzzed_fork(Fork::Hegota).is_err());
    }

    /// Every pre-Paris historical fork supported by LEVM for archive execution is strictly
    /// ordered before `Fork::Paris`, explicitly classified by `fuzzed_fork`, and gates
    /// historical opcodes at their EIP activation forks.
    #[test]
    fn pre_paris_forks_are_explicitly_classified_and_ordered() {
        let pre_paris = [
            Fork::Frontier,
            Fork::FrontierThawing,
            Fork::Homestead,
            Fork::DaoFork,
            Fork::Tangerine,
            Fork::SpuriousDragon,
            Fork::Byzantium,
            Fork::Constantinople,
            Fork::Petersburg,
            Fork::Istanbul,
            Fork::MuirGlacier,
            Fork::Berlin,
            Fork::London,
            Fork::ArrowGlacier,
            Fork::GrayGlacier,
        ];
        assert!(pre_paris.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(*pre_paris.last().unwrap() < Fork::Paris);
        for fork in pre_paris {
            let reason = fuzzed_fork(fork).expect_err("pre-Paris fork must be classified");
            assert!(!reason.is_empty(), "{fork:?}");
        }
        // Historical opcode activation boundaries: REVERT (0xfd, Byzantium),
        // SHL (0x1b, Constantinople), CHAINID (0x46, Istanbul), BASEFEE (0x48, London).
        assert!(!is_instruction(Fork::SpuriousDragon, 0xfd));
        assert!(is_instruction(Fork::Byzantium, 0xfd));
        assert!(!is_instruction(Fork::Byzantium, 0x1b));
        assert!(is_instruction(Fork::Constantinople, 0x1b));
        assert!(!is_instruction(Fork::Petersburg, 0x46));
        assert!(is_instruction(Fork::Istanbul, 0x46));
        assert!(!is_instruction(Fork::Berlin, 0x48));
        assert!(is_instruction(Fork::London, 0x48));
    }
}
