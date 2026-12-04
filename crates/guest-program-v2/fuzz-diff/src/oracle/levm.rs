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

use std::collections::BTreeMap;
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
    calc_excess_blob_gas,
};
use ethrex_common::validation::{validate_block_access_list_size, validate_block_pre_execution};
use ethrex_common::{Address as NAddress, H256, NativeCrypto, U256 as NU256};
use ethrex_levm::errors::{ExceptionalHalt, PrecompileError};
use ethrex_vm::{BlockExecutionResult, Evm, EvmError, TxResult, TxStatus, VMError, VmDatabase};
use primitives::{Address, B256, U256};

use super::system_contracts::{SYSTEM_ADDRESSES, SYSTEM_CONTRACTS};
use super::{Error, Oracle};
use crate::bal::{AccountBal, Bal};
use crate::case::{
    Account, CHAIN_ID, Case, CaseFork, Env, World, block_hash, parse_address, parse_bytes,
};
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
        terminal_total_difficulty: Some(0),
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
        Ok(ChainConfig::clone(&self.config))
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

/// A parent the case's header can follow, for `validate_block_pre_execution`: the same gas
/// limit, gas used at the target (so the base fee carries over unchanged), the block and second
/// before, and a blob gas pair from which the node's own `calc_excess_blob_gas` gives the case's
/// excess blob gas. `None` when no candidate does.
fn parent(env: &Env, config: &ChainConfig) -> Option<BlockHeader> {
    let schedule = config.get_fork_blob_schedule(env.timestamp)?;
    let fork = config.fork(env.timestamp);
    let gas_per_blob = u64::from(GAS_PER_BLOB);
    let target = u64::from(schedule.target) * gas_per_blob;
    let max = u64::from(schedule.max) * gas_per_blob;
    let excess = env.excess_blob_gas;
    // (parent excess, parent blob gas used): none at all; a full parent, which both of
    // EIP-7918's branches carry to the same excess; one from zero below the reserve price; and
    // one at the target above it.
    let candidates = [
        Some((0, 0)),
        (excess + target)
            .checked_sub(max)
            .map(|parent| (parent, max)),
        (excess + target <= max).then_some((0, excess + target)),
        excess
            .checked_sub(target * (max - target) / max)
            .map(|parent| (parent, target)),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(|(parent_excess, used)| {
            let parent = BlockHeader {
                ommers_hash: *DEFAULT_OMMERS_HASH,
                number: env.number.checked_sub(1)?,
                timestamp: env.timestamp.checked_sub(1)?,
                gas_limit: env.gas_limit,
                gas_used: env.gas_limit / ELASTICITY_MULTIPLIER,
                base_fee_per_gas: Some(env.base_fee),
                excess_blob_gas: Some(parent_excess),
                blob_gas_used: Some(used),
                ..BlockHeader::default()
            };
            (calc_excess_blob_gas(&parent, schedule, fork) == excess).then_some(parent)
        })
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
    gas_spent: u64,
    gas_used: u64,
    state_gas: u64,
    logs: Vec<Log>,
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
    let status = match breakdown.status {
        TxStatus::Success => Status::Success,
        TxStatus::Revert => Status::Revert,
        // Block import does not say which halt: the build path does.
        TxStatus::Halt => Status::Failed,
    };
    Ok(Run {
        status,
        gas_spent: receipt.cumulative_gas_used,
        gas_used: breakdown.gas_used,
        state_gas: breakdown.state_gas_used,
        logs: logs(receipt),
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
    Ok(Run {
        status: status(&report.result, case.tx.to.as_ref()),
        gas_spent: receipt.cumulative_gas_used,
        gas_used: report.gas_used,
        state_gas: report.state_gas_used,
        logs: logs(&receipt),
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
    .sorted()
}

/// The report of one path as an outcome: the block's gas is its one transaction's.
fn outcome(case: &Case, run: &Run, ignore: &[Address]) -> Result<Outcome, Error> {
    let regular = run.gas_used.saturating_sub(run.state_gas);
    Ok(Outcome {
        status: run.status.clone(),
        gas_used: run.gas_spent,
        block_regular_gas: Some(regular),
        block_state_gas: Some(run.state_gas),
        block_gas: regular.max(run.state_gas),
        output: run.output.clone(),
        logs: run.logs.clone(),
        post: post(&case.pre, &run.updates, ignore).map_err(Error::Failed)?,
        bal: run.bal.as_ref().map(|list| bal(list, ignore)),
    })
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
        if let Some(list) = &imported.bal {
            // `Blockchain::execute_block` checks the list's size after execution
            // (`validate_block_access_list_hash`); the header's hash is a placeholder, so the
            // size check runs alone. The system contracts' entries are the harness's, not the
            // case's: when the list fits the gas limit without them, no real chain has the case.
            if validate_block_access_list_size(&block.header, &config, list).is_err() {
                let own = BlockAccessList::from_accounts(
                    list.accounts()
                        .iter()
                        .filter(|account| !ignore.contains(&from_address(&account.address)))
                        .cloned()
                        .collect(),
                );
                if validate_block_access_list_size(&block.header, &config, &own).is_ok() {
                    return Err(Error::Unsupported(SYSTEM_ITEMS_OVER_CAP.into()));
                }
                return rejected();
            }
            let (result, updates) = parallel(case, &block, list).map_err(Error::Failed)?;
            let receipt = result
                .receipts
                .first()
                .map(|receipt| (receipt.cumulative_gas_used, logs(receipt)));
            if receipt != Some((imported.gas_spent, imported.logs.clone()))
                || result.block_gas_used != reported.block_gas
            {
                return Err(Error::Failed(format!(
                    "parallel import differs: receipt {receipt:?} block gas {}, the import's \
                     {} and {}",
                    result.block_gas_used, imported.gas_spent, reported.block_gas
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
        }
        Ok(reported)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::case::call_case;
    use crate::generate::{Target, generate_for};

    /// The opcodes LEVM runs under `fork`, read from LEVM itself: each byte alone as the code
    /// of a call, run through the executor above (block import), and every byte LEVM does not
    /// halt on as an invalid opcode is one its table for the fork enables.
    fn levm_opcodes(fork: CaseFork) -> BTreeSet<u8> {
        (0..=u8::MAX)
            .filter(|&op| {
                let mut case = call_case(&[op], 100_000);
                case.fork = fork;
                let outcome = Levm
                    .run(&case)
                    .unwrap_or_else(|error| panic!("{op:#04x}: {error:?}"));
                assert_ne!(outcome.status, Status::Rejected, "{op:#04x}");
                outcome.status != Status::Halt(HaltKind::InvalidOpcode)
            })
            .collect()
    }

    /// The opcodes in `code`, instruction by instruction: push data and the immediates of
    /// DUPN, SWAPN and EXCHANGE are skipped.
    fn opcodes_of(code: &[u8], found: &mut BTreeSet<u8>) {
        let mut pc = 0;
        while let Some(&op) = code.get(pc) {
            found.insert(op);
            pc += 1 + match op {
                0x60..=0x7f => usize::from(op - 0x5f),
                0xe6..=0xe8 => 1,
                _ => 0,
            };
        }
    }

    /// Every opcode LEVM's table enables under each fork the fuzzer runs, and every transaction
    /// type LEVM knows that the fuzzer runs (`fuzzed_tx_type`), appears in the generated cases.
    /// The lists come from LEVM, so an opcode or a type added to it fails this test until the
    /// generator produces it (or, for a type, `fuzzed_tx_type` says why not).
    #[test]
    fn the_generator_covers_every_opcode_and_transaction_type_levm_runs() {
        const CASES_PER_TARGET: u64 = 400;
        let fuzzed_forks: Vec<CaseFork> = [Fork::BPO2, Fork::Amsterdam]
            .into_iter()
            .map(|fork| fuzzed_fork(fork).unwrap())
            .collect();
        let wanted_types: BTreeSet<u8> = (0..=u8::MAX)
            .filter_map(TxType::from_u8)
            .filter_map(|tx_type| fuzzed_tx_type(tx_type).ok())
            .collect();
        for fork in fuzzed_forks {
            let enabled = levm_opcodes(fork);
            // The probe reads the table: SLOTNUM and DUPN are Amsterdam's alone.
            assert!(
                enabled.len() > 140,
                "{}: {} opcodes",
                fork.name(),
                enabled.len()
            );
            assert_eq!(
                enabled.contains(&0x4b) && enabled.contains(&0xe6),
                fork == CaseFork::Amsterdam
            );
            let mut generated = BTreeSet::new();
            let mut types = BTreeSet::new();
            for target in Target::ALL {
                for index in 0..CASES_PER_TARGET {
                    let case = generate_for(target, fork, 1, index);
                    types.insert(case.tx.tx_type);
                    for account in case.pre.values() {
                        opcodes_of(&account.code, &mut generated);
                    }
                    if case.tx.to.is_none() {
                        opcodes_of(&case.tx.data, &mut generated);
                    }
                }
            }
            let missing: Vec<String> = enabled
                .difference(&generated)
                .map(|op| format!("{op:#04x}"))
                .collect();
            assert!(
                missing.is_empty(),
                "{}: LEVM runs opcodes the generator never emits: {}",
                fork.name(),
                missing.join(" ")
            );
            let missing: Vec<&u8> = wanted_types.difference(&types).collect();
            assert!(
                missing.is_empty(),
                "{}: transaction types LEVM runs that the generator never emits: {missing:?}",
                fork.name()
            );
        }
    }

    /// The forks the fuzzer runs are the ones `CaseFork` has.
    #[test]
    fn the_fuzzed_forks_are_the_case_forks() {
        assert_eq!(fuzzed_fork(Fork::BPO2), Ok(CaseFork::Bpo2));
        assert_eq!(fuzzed_fork(Fork::Amsterdam), Ok(CaseFork::Amsterdam));
        assert!(fuzzed_fork(Fork::Hegota).is_err());
    }
}
