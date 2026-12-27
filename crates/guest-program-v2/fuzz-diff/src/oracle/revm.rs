//! Oracle 2: revm at `REVM_VERSION`, in process, configured for Amsterdam as a
//! chain spec configures it (EIP-8037 and EIP-2780 on, six blobs per transaction, Amsterdam's
//! blob fee fraction). revm takes the sender as given and recovers each authority itself, so a
//! case whose transaction signature is broken on purpose is not run here; the other three
//! executors judge it. The post-state is revm's own commit into a `CacheDB`, read the way a
//! state root reads it after EIP-161: an account with no nonce, balance or code is absent. Its
//! block access list is what revm's `BalDatabase` builds from that commit at index 1. Block
//! hashes are `EmptyDB`'s, the convention every executor here follows.

use revm::context::{BlockEnv, CfgEnv, Context, TxEnv};
use revm::context_interface::block::BlobExcessGasAndPrice;
use revm::context_interface::either::Either;
use revm::context_interface::result::{EVMError, ExecutionResult, HaltReason};
use revm::context_interface::transaction::{
    AccessList, AccessListItem, Authorization, SignedAuthorization,
};
use revm::database::{CacheDB, EmptyDB};
use revm::database_interface::bal::BalDatabase;
use revm::primitives::hardfork::SpecId;
use revm::primitives::{Address as RAddress, B256 as RB256, Bytes, TxKind, U256 as RU256};
use revm::state::bal::BlockAccessIndex;
use revm::state::bal::alloy::AlloyBal;
use revm::state::{AccountInfo, Bytecode};
use revm::{ExecuteCommitEvm, MainBuilder, MainContext};

use primitives::{Address, B256, U256};

use super::{Error, Oracle};
use crate::bal::{AccountBal, Bal};
use crate::case::{Account, CHAIN_ID, Case, CaseFork, Signature, World};
use crate::outcome::{HaltKind, Log, Outcome, Status};

pub struct Revm;

/// `vm/gas.py`'s `BLOB_BASE_FEE_UPDATE_FRACTION` for Amsterdam and BPO2.
const BLOB_BASE_FEE_UPDATE_FRACTION: u64 = 11_684_671;

fn to_address(address: &Address) -> RAddress {
    RAddress::from(address.0)
}

fn to_u256(value: &U256) -> RU256 {
    RU256::from_be_bytes(value.to_be_bytes())
}

fn from_u256(value: &RU256) -> U256 {
    U256::from_be_bytes(&value.to_be_bytes::<32>())
}

fn index(index: BlockAccessIndex) -> u32 {
    u32::try_from(index.get()).unwrap_or(u32::MAX)
}

fn bal(list: &AlloyBal) -> Bal {
    Bal {
        accounts: list
            .iter()
            .map(|account| {
                (
                    Address(account.address.0.0),
                    AccountBal {
                        storage_changes: account
                            .storage_changes
                            .iter()
                            .map(|slot| {
                                (
                                    from_u256(&slot.slot),
                                    slot.changes
                                        .iter()
                                        .map(|change| {
                                            (
                                                index(change.block_access_index),
                                                from_u256(&change.new_value),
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
                                (
                                    index(change.block_access_index),
                                    from_u256(&change.post_balance),
                                )
                            })
                            .collect(),
                        nonce_changes: account
                            .nonce_changes
                            .iter()
                            .map(|change| (index(change.block_access_index), change.new_nonce))
                            .collect(),
                        code_changes: account
                            .code_changes
                            .iter()
                            .map(|change| {
                                (index(change.block_access_index), change.new_code.to_vec())
                            })
                            .collect(),
                    },
                )
            })
            .collect(),
    }
    .sorted()
}

/// revm's halt as the spec's class. `target` is the transaction's recipient: a precompile
/// failure of the top frame is the failure of the precompile there.
fn halt_kind(reason: &HaltReason, target: Option<&Address>) -> HaltKind {
    match reason {
        HaltReason::PrecompileError | HaltReason::PrecompileErrorWithContext(_) => target
            .and_then(HaltKind::of_precompile_failure)
            .unwrap_or_else(|| HaltKind::Other(format!("{reason:?}"))),
        HaltReason::OutOfGas(_) => HaltKind::OutOfGas,
        HaltReason::StackUnderflow => HaltKind::StackUnderflow,
        HaltReason::StackOverflow => HaltKind::StackOverflow,
        HaltReason::InvalidJump => HaltKind::InvalidJumpDest,
        HaltReason::OpcodeNotFound | HaltReason::InvalidFEOpcode => HaltKind::InvalidOpcode,
        HaltReason::StateChangeDuringStaticCall => HaltKind::WriteInStaticContext,
        HaltReason::OutOfOffset => HaltKind::OutOfBoundsRead,
        HaltReason::CreateCollision => HaltKind::AddressCollision,
        HaltReason::CreateContractStartingWithEF => HaltKind::InvalidContractPrefix,
        // The spec raises OutOfGasError for a deployed code past MAX_CODE_SIZE
        // (vm/interpreter.py process_create) and an initcode past MAX_INIT_CODE_SIZE
        // (vm/instructions/system.py create and create2).
        HaltReason::CreateContractSizeLimit | HaltReason::CreateInitCodeSizeLimit => {
            HaltKind::OutOfGas
        }
        other => HaltKind::Other(format!("{other:?}")),
    }
}

impl Oracle for Revm {
    fn name(&self) -> &'static str {
        "revm"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        let tx = &case.tx;
        if tx.signature != Signature::Valid {
            return Err(Error::Unsupported(
                "revm takes the sender as given and cannot judge a transaction signature".into(),
            ));
        }
        let mut db = CacheDB::<EmptyDB>::default();
        for (address, account) in &case.pre {
            let code =
                Bytecode::new_raw_checked(Bytes::from(account.code.clone())).map_err(|error| {
                    Error::Unsupported(format!("revm refuses the pre-state code: {error:?}"))
                })?;
            db.insert_account_info(
                to_address(address),
                AccountInfo {
                    balance: to_u256(&account.balance),
                    nonce: account.nonce,
                    code_hash: code.hash_slow(),
                    account_id: None,
                    code: Some(code),
                },
            );
            for (key, value) in &account.storage {
                db.insert_account_storage(
                    to_address(address),
                    RU256::from_be_bytes(key.0),
                    to_u256(value),
                )
                .map_err(|error| Error::Failed(format!("storage: {error:?}")))?;
            }
        }
        let env = &case.env;
        // revm has no BPO2 of its own: Osaka with BPO2's blob schedule is its rules.
        let spec = match case.fork {
            CaseFork::Amsterdam => SpecId::AMSTERDAM,
            CaseFork::Bpo2 => SpecId::OSAKA,
        };
        let mut cfg = CfgEnv::new_with_spec(spec);
        cfg.chain_id = CHAIN_ID;
        cfg.max_blobs_per_tx = Some(6);
        cfg.blob_base_fee_update_fraction = Some(BLOB_BASE_FEE_UPDATE_FRACTION);
        let block = BlockEnv {
            number: RU256::from(env.number),
            beneficiary: to_address(&env.coinbase),
            timestamp: RU256::from(env.timestamp),
            gas_limit: env.gas_limit,
            basefee: env.base_fee,
            difficulty: RU256::ZERO,
            prevrandao: Some(RB256::from(env.prev_randao.0)),
            blob_excess_gas_and_price: Some(BlobExcessGasAndPrice::new(
                env.excess_blob_gas,
                BLOB_BASE_FEE_UPDATE_FRACTION,
            )),
            slot_num: env.slot_number,
        };
        let authorization_list = tx
            .authorizations
            .iter()
            .map(|authorization| {
                let signed = authorization.signed();
                Either::Left(SignedAuthorization::new_unchecked(
                    Authorization {
                        chain_id: to_u256(&authorization.chain_id),
                        address: to_address(&authorization.address),
                        nonce: authorization.nonce,
                    },
                    signed.v as u8,
                    RU256::from_be_bytes(signed.r),
                    RU256::from_be_bytes(signed.s),
                ))
            })
            .collect();
        let tx_env = TxEnv {
            tx_type: tx.tx_type,
            caller: to_address(&tx.sender()),
            gas_limit: tx.gas_limit,
            gas_price: tx.gas_price,
            kind: tx
                .to
                .map_or(TxKind::Create, |to| TxKind::Call(to_address(&to))),
            value: to_u256(&tx.value),
            data: Bytes::from(tx.data.clone()),
            nonce: tx.nonce,
            chain_id: tx.chain_id,
            access_list: AccessList(
                tx.access_list
                    .iter()
                    .map(|(address, keys)| AccessListItem {
                        address: to_address(address),
                        storage_keys: keys.iter().map(|key| RB256::from(key.0)).collect(),
                    })
                    .collect(),
            ),
            gas_priority_fee: (tx.tx_type >= 2).then_some(tx.priority_fee),
            blob_hashes: tx
                .blob_hashes
                .iter()
                .map(|hash| RB256::from(hash.0))
                .collect(),
            max_fee_per_blob_gas: tx.max_fee_per_blob_gas,
            authorization_list,
        };
        let mut db = BalDatabase::new(db).with_bal_builder();
        db.bal_state.bal_index = BlockAccessIndex::new(1);
        let mut evm = Context::mainnet()
            .with_db(db)
            .with_cfg(cfg)
            .with_block(block)
            .build_mainnet();
        let result = match evm.transact_commit(tx_env) {
            Ok(result) => result,
            Err(EVMError::Transaction(_) | EVMError::Header(_)) => {
                return Ok(Outcome::rejected(&case.pre));
            }
            Err(error) => return Err(Error::Failed(format!("{error:?}"))),
        };
        let (status, gas, logs, output) = match result {
            ExecutionResult::Success {
                gas, logs, output, ..
            } => (Status::Success, gas, logs, output.into_data().to_vec()),
            ExecutionResult::Revert { gas, logs, output } => {
                (Status::Revert, gas, logs, output.to_vec())
            }
            ExecutionResult::Halt { reason, gas, logs } => {
                let kind = halt_kind(&reason, case.tx.to.as_ref());
                (Status::Halt(kind), gas, logs, Vec::new())
            }
        };
        let bal = evm
            .ctx
            .journaled_state
            .database
            .bal_state
            .take_built_alloy_bal()
            .filter(|_| case.fork == CaseFork::Amsterdam)
            .map(|list| self::bal(&list));
        let db = &evm.ctx.journaled_state.database.db;
        let mut post = World::new();
        for (address, account) in &db.cache.accounts {
            let info = &account.info;
            let code = match &info.code {
                Some(code) => code.original_byte_slice().to_vec(),
                None => db
                    .cache
                    .contracts
                    .get(&info.code_hash)
                    .map(|code| code.original_byte_slice().to_vec())
                    .unwrap_or_default(),
            };
            let entry = Account {
                nonce: info.nonce,
                balance: from_u256(&info.balance),
                code,
                storage: account
                    .storage
                    .iter()
                    .filter(|(_, value)| !value.is_zero())
                    .map(|(key, value)| (B256(key.to_be_bytes::<32>()), from_u256(value)))
                    .collect(),
            };
            if !entry.is_empty() {
                post.insert(Address(address.0.0), entry);
            }
        }
        // Before EIP-7778 the block counts what the sender pays, after refunds and the floor.
        let (regular, state) = match case.fork {
            CaseFork::Amsterdam => (gas.block_regular_gas_used(), gas.block_state_gas_used()),
            CaseFork::Bpo2 => (gas.tx_gas_used(), 0),
        };
        Ok(Outcome {
            status,
            gas_used: gas.tx_gas_used(),
            block_regular_gas: Some(regular),
            block_state_gas: Some(state),
            block_gas: regular.max(state),
            output: Some(output),
            logs: logs
                .iter()
                .map(|log| Log {
                    address: Address(log.address.0.0),
                    topics: log.topics().iter().map(|topic| B256(topic.0)).collect(),
                    data: log.data.data.to_vec(),
                })
                .collect(),
            post,
            bal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::call_case;
    use crate::oracle::ours::Ours;
    use crate::outcome::compare;

    #[test]
    fn mulmod_agrees_with_the_spec_under_the_pinned_ruint() {
        // MULMOD(2^255, 2^256 - 1, 2^255 - 1) is 1 (both factors are 1 modulo 2^255 - 1).
        // ruint 1.21.0's mul_mod fast path for operands with nonzero high limbs returns
        // 2^256 - 2^192 here; Cargo.lock keeps ruint at 1.20.0.
        let mut code = vec![0x7f, 0x7f];
        code.extend([0xff; 31]);
        code.push(0x7f);
        code.extend([0xff; 32]);
        code.extend([0x7f, 0x80]);
        code.extend([0x00; 31]);
        code.extend([0x09, 0x5f, 0x55]);
        let case = call_case(&code, 200_000);
        let ours = Ours.run(&case).unwrap();
        let theirs = Revm.run(&case).unwrap();
        assert_eq!(ours.status, Status::Success);
        assert!(
            compare(&ours, &theirs).is_empty(),
            "{:?}",
            compare(&ours, &theirs)
        );
        let stored = &ours.post[&case.tx.to.unwrap()].storage[&B256::ZERO];
        assert_eq!(*stored, U256::ONE);
    }
}
