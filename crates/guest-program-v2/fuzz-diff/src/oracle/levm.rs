//! Oracle 1: ethrex's LEVM at tag v29.0.0, in process. The transaction
//! takes the path a block of ethrex's takes: decoded from the same signed bytes, its chain id
//! checked against the chain (`validation.rs`), its sender recovered, the environment built as
//! `LEVM::setup_env_with_config` builds it, one `VM::execute`, and the post-state from
//! `get_state_transitions`, the account updates ethrex applies to its trie. Its block access
//! list is recorded as `LEVM::execute_block` records a transaction's: at index 1, the sender
//! marked touched before execution.

use std::sync::Arc;

use crypto::Crypto;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::{
    AccountState, ChainConfig, Code, CodeMetadata, Fork, ForkBlobSchedule, Transaction,
};
use ethrex_common::{Address as EAddress, H256, NativeCrypto, U256 as EU256};
use ethrex_levm::db::Database;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::errors::{DatabaseError, ExceptionalHalt, PrecompileError, TxResult, VMError};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::utils::get_base_fee_per_blob_gas;
use ethrex_levm::vm::{VM, VMType};
use ethrex_levm::{EVMConfig, Environment};
use primitives::{Address, B256, U256};

use super::{Error, Oracle};
use crate::bal::{AccountBal, Bal};
use crate::case::{CHAIN_ID, Case, CaseFork, World, block_hash};
use crate::outcome::{HaltKind, Log, Outcome, Status};

pub struct Levm;

fn to_address(address: &Address) -> EAddress {
    EAddress::from_slice(&address.0)
}

fn from_address(address: &EAddress) -> Address {
    Address(address.0)
}

fn to_u256(value: &U256) -> EU256 {
    EU256::from_big_endian(&value.to_be_bytes())
}

fn from_u256(value: &EU256) -> U256 {
    U256::from_be_bytes(&value.to_big_endian())
}

/// The case's fork with its blob schedule at the pinned spec (`vm/gas.py`: target 14, max
/// 21, update fraction 11,684,671 in Amsterdam and BPO2 alike), as a chain config would carry it.
fn config(fork: CaseFork) -> EVMConfig {
    EVMConfig::new(
        match fork {
            CaseFork::Amsterdam => Fork::Amsterdam,
            CaseFork::Bpo2 => Fork::BPO2,
        },
        ForkBlobSchedule {
            target: 14,
            max: 21,
            base_fee_update_fraction: 11_684_671,
        },
    )
}

/// The pre-state as LEVM's store: every fork active from genesis.
struct Store {
    world: World,
}

impl Database for Store {
    fn get_account_state(&self, address: EAddress) -> Result<AccountState, DatabaseError> {
        let Some(account) = self.world.get(&from_address(&address)) else {
            return Ok(AccountState::default());
        };
        let code_hash = H256(keccak(&account.code));
        Ok(AccountState {
            nonce: account.nonce,
            balance: to_u256(&account.balance),
            // LEVM only asks whether the account has storage (`has_storage`).
            storage_root: if account.storage.is_empty() {
                *ethrex_common::constants::EMPTY_TRIE_HASH
            } else {
                H256::repeat_byte(0x5a)
            },
            code_hash,
        })
    }

    fn get_storage_value(&self, address: EAddress, key: H256) -> Result<EU256, DatabaseError> {
        Ok(self
            .world
            .get(&from_address(&address))
            .and_then(|account| account.storage.get(&B256(key.0)))
            .map(to_u256)
            .unwrap_or_default())
    }

    fn get_block_hash(&self, number: u64) -> Result<H256, DatabaseError> {
        Ok(H256(block_hash(number).0))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig {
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
            amsterdam_time: Some(0),
            terminal_total_difficulty: Some(0),
            ..ChainConfig::default()
        })
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        if code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH {
            return Ok(Code::from_bytecode(Default::default(), &NativeCrypto));
        }
        self.world
            .values()
            .find(|account| keccak(&account.code) == code_hash.0)
            .map(|account| Code::from_bytecode(account.code.clone().into(), &NativeCrypto))
            .ok_or_else(|| DatabaseError::Custom(format!("no code {code_hash:#x}")))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        self.get_account_code(code_hash).map(|code| CodeMetadata {
            length: code.len() as u64,
        })
    }
}

fn keccak(data: &[u8]) -> [u8; 32] {
    crypto::HostCrypto.keccak256(data).0
}

fn bal(list: &BlockAccessList) -> Bal {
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
    .sorted()
}

/// LEVM's halt as the spec's class. `target` is the transaction's recipient: a precompile
/// failure of the top frame is the failure of the precompile there.
fn halt_kind(halt: &ExceptionalHalt, target: Option<&Address>) -> HaltKind {
    match halt {
        ExceptionalHalt::Precompile(PrecompileError::NotEnoughGas) => HaltKind::OutOfGas,
        ExceptionalHalt::Precompile(_) => target
            .and_then(HaltKind::of_precompile_failure)
            .unwrap_or_else(|| HaltKind::Other(format!("{halt:?}"))),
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
        other => HaltKind::Other(format!("{other:?}")),
    }
}

/// `calculate_gas_price_for_tx` for L1.
fn gas_price(tx: &Transaction, base_fee: u64) -> Option<EU256> {
    let Some(priority_fee) = tx.max_priority_fee() else {
        return Some(tx.gas_price());
    };
    let max_fee = tx.max_fee_per_gas()?;
    if base_fee > max_fee {
        return None;
    }
    Some(EU256::from(
        priority_fee.checked_add(base_fee)?.min(max_fee),
    ))
}

impl Oracle for Levm {
    fn name(&self) -> &'static str {
        "levm"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        let rejected = || Ok(Outcome::rejected(&case.pre));
        let raw = case.tx.encode();
        let Ok(tx) = Transaction::decode_canonical(&raw) else {
            return rejected();
        };
        if tx.chain_id().is_some_and(|chain_id| chain_id != CHAIN_ID) {
            return rejected();
        }
        let Ok(sender) = tx.sender(&NativeCrypto) else {
            return rejected();
        };
        let config = config(case.fork);
        let env = &case.env;
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(Some(env.excess_blob_gas), &config)
            .map_err(|error| Error::Failed(format!("blob fee: {error}")))?;
        let Some(gas_price) = gas_price(&tx, env.base_fee) else {
            return rejected();
        };
        let environment = Environment {
            origin: sender,
            gas_limit: tx.gas_limit(),
            config,
            block_number: env.number,
            coinbase: to_address(&env.coinbase),
            timestamp: env.timestamp,
            prev_randao: Some(H256(env.prev_randao.0)),
            difficulty: EU256::zero(),
            slot_number: EU256::from(env.slot_number),
            chain_id: EU256::from(CHAIN_ID),
            base_fee_per_gas: EU256::from(env.base_fee),
            base_blob_fee_per_gas,
            gas_price,
            block_excess_blob_gas: Some(env.excess_blob_gas),
            block_blob_gas_used: None,
            tx_blob_hashes: tx.blob_versioned_hashes(),
            tx_max_priority_fee_per_gas: tx.max_priority_fee().map(EU256::from),
            tx_max_fee_per_gas: tx.max_fee_per_gas().map(EU256::from),
            tx_max_fee_per_blob_gas: tx.max_fee_per_blob_gas(),
            tx_nonce: tx.nonce(),
            block_gas_limit: env.gas_limit,
            is_privileged: false,
            fee_token: None,
            disable_balance_check: false,
            disable_nonce_check: false,
            disable_gas_allowance_check: false,
            disable_sender_eoa_check: false,
            is_system_call: false,
        };
        let mut db = GeneralizedDatabase::new(Arc::new(Store {
            world: case.pre.clone(),
        }));
        if case.fork == CaseFork::Amsterdam {
            db.enable_bal_recording();
            db.set_bal_index(1);
            if let Some(recorder) = db.bal_recorder_mut() {
                recorder.record_touched_address(sender);
            }
        }
        let report = {
            let mut vm = match VM::new(
                environment,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            ) {
                Ok(vm) => vm,
                Err(VMError::TxValidation(_)) => return rejected(),
                Err(error) => return Err(Error::Failed(format!("VM::new: {error}"))),
            };
            match vm.execute() {
                Ok(report) => report,
                Err(VMError::TxValidation(_)) => return rejected(),
                Err(error) => return Err(Error::Failed(format!("execute: {error}"))),
            }
        };
        let status = match &report.result {
            TxResult::Success => Status::Success,
            TxResult::Revert(VMError::RevertOpcode) => Status::Revert,
            TxResult::Revert(VMError::ExceptionalHalt(halt)) => {
                Status::Halt(halt_kind(halt, case.tx.to.as_ref()))
            }
            TxResult::Revert(other) => Status::Halt(HaltKind::Other(format!("{other:?}"))),
        };
        let updates = db
            .get_state_transitions()
            .map_err(|error| Error::Failed(format!("state transitions: {error}")))?;
        let mut post = case.pre.clone();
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
            if let Some(info) = &update.info {
                account.nonce = info.nonce;
                account.balance = from_u256(&info.balance);
            }
            if let Some(code) = &update.code {
                account.code = code.code().to_vec();
            }
            for (key, value) in &update.added_storage {
                if value.is_zero() {
                    account.storage.remove(&B256(key.0));
                } else {
                    account.storage.insert(B256(key.0), from_u256(value));
                }
            }
        }
        let bal = db.take_bal().map(|list| self::bal(&list));
        let regular = report.gas_used.saturating_sub(report.state_gas_used);
        Ok(Outcome {
            status,
            gas_used: report.gas_spent,
            block_regular_gas: Some(regular),
            block_state_gas: Some(report.state_gas_used),
            block_gas: regular.max(report.state_gas_used),
            output: Some(report.output.to_vec()),
            logs: report
                .logs
                .iter()
                .map(|log| Log {
                    address: from_address(&log.address),
                    topics: log.topics.iter().map(|topic| B256(topic.0)).collect(),
                    data: log.data.to_vec(),
                })
                .collect(),
            post,
            bal,
        })
    }
}
