//! The guest's EVM: `evm::execution::process_transaction` over an in-memory source, the way
//! `evm::test_vector` runs a state test, on a fresh overlay, block counters and frame pool, as
//! the block's transaction 0; its block access list is the overlay's, encoded and read back.

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::execution::{self, BlockEnv, BlockGas, Feature, TxError};
use evm::fork::{Amsterdam, Bpo2, Fork};
use evm::gas;
use evm::interpreter::{Exception, Pool};
use evm::logs::Logs;
use evm::state::{Account, State, StateError, StateSource};
use primitives::{Address, B256, U256};

use super::{Error, Oracle};
use crate::bal;
use crate::case::{CHAIN_ID, Case, CaseFork, World, ancestors, block_hash};
use crate::outcome::{HaltKind, Log, Outcome, Status};

pub struct Ours;

/// The case's pre-state as the overlay's source.
struct Source<'a> {
    world: &'a World,
    codes: BTreeMap<B256, &'a [u8]>,
}

impl<'a> Source<'a> {
    fn new(world: &'a World) -> Self {
        let codes = world
            .values()
            .map(|account| (HostCrypto.keccak256(&account.code), account.code.as_slice()))
            .collect();
        Self { world, codes }
    }
}

impl<'a> StateSource<'a> for Source<'a> {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        crypto: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.world.get(address).map(|account| Account {
            nonce: U256::from_u64(account.nonce),
            balance: account.balance,
            code_hash: crypto.keccak256(&account.code),
        }))
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        Ok(self
            .world
            .get(address)
            .and_then(|account| account.storage.get(key))
            .copied()
            .unwrap_or(U256::ZERO))
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'a [u8], StateError> {
        self.codes
            .get(code_hash)
            .copied()
            .ok_or(StateError::MissingCode)
    }
}

pub fn halt_kind(exception: Exception) -> HaltKind {
    match exception {
        Exception::OutOfGas => HaltKind::OutOfGas,
        Exception::StackUnderflow => HaltKind::StackUnderflow,
        Exception::StackOverflow => HaltKind::StackOverflow,
        Exception::InvalidJumpDest => HaltKind::InvalidJumpDest,
        Exception::InvalidOpcode => HaltKind::InvalidOpcode,
        Exception::InvalidParameter => HaltKind::InvalidParameter,
        Exception::WriteInStaticContext => HaltKind::WriteInStaticContext,
        Exception::OutOfBoundsRead => HaltKind::OutOfBoundsRead,
        Exception::InvalidContractPrefix => HaltKind::InvalidContractPrefix,
        Exception::AddressCollision => HaltKind::AddressCollision,
        Exception::KzgProofError => HaltKind::KzgProofError,
        Exception::ExceptionalHalt => HaltKind::ExceptionalHalt,
    }
}

impl Oracle for Ours {
    fn name(&self) -> &'static str {
        "ours"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        match case.fork {
            CaseFork::Amsterdam => run::<Amsterdam>(case),
            CaseFork::Bpo2 => run::<Bpo2>(case),
        }
    }
}

/// The case under fork `F`'s rules; a fork without a block access list reports none.
fn run<F: Fork>(case: &Case) -> Result<Outcome, Error> {
    let raw = case.tx.encode();
    let decoded = evm::transaction::decode_transaction(&raw).ok();
    let slots = case.pre.values().map(|account| account.storage.len()).sum();
    let (accounts, slots) =
        execution::overlay_capacity::<F>(decoded.as_ref(), case.pre.len(), slots);
    let mut state = State::new(Source::new(&case.pre), accounts, slots);
    if !F::BLOCK_ACCESS_LIST {
        state.without_access_list();
    }
    let block_hashes: Vec<B256> = ancestors(case.env.number).map(block_hash).collect();
    let env = BlockEnv {
        chain_id: U256::from_u64(CHAIN_ID),
        coinbase: case.env.coinbase,
        number: case.env.number,
        timestamp: case.env.timestamp,
        prev_randao: case.env.prev_randao,
        gas_limit: case.env.gas_limit,
        base_fee_per_gas: U256::from_u64(case.env.base_fee),
        excess_blob_gas: case.env.excess_blob_gas,
        blob_base_fee: gas::blob_base_fee::<F>(case.env.excess_blob_gas),
        slot_number: case.env.slot_number,
        block_hashes: &block_hashes,
    };
    let mut block_gas = BlockGas::default();
    let mut logs = Logs::new();
    let mut pool = Pool::default();
    let executed = match execution::process_transaction::<F, _, _>(
        &mut state,
        &env,
        &mut block_gas,
        &mut logs,
        &mut pool,
        0,
        &raw,
        &HostCrypto,
    ) {
        Ok(executed) => executed,
        Err(TxError::Invalid) => return Ok(Outcome::rejected(&case.pre)),
        Err(TxError::Blocked(Feature::Opcode(op))) => {
            return Err(Error::Blocked(format!("opcode {op:#04x}")));
        }
        Err(TxError::Fatal(fatal)) => return Err(Error::Failed(format!("fatal {fatal:?}"))),
    };
    let status = match (executed.succeeded, executed.exception) {
        (true, _) => Status::Success,
        (false, Some(exception)) => Status::Halt(halt_kind(exception)),
        (false, None) => Status::Revert,
    };
    let output = pool.last_output().to_vec();
    let logs = logs
        .iter()
        .map(|log| Log {
            address: log.address,
            topics: log.topics.to_vec(),
            data: log.data.to_vec(),
        })
        .collect();
    let bal = if F::BLOCK_ACCESS_LIST {
        let mut encoded = Vec::new();
        state
            .block_access_list(&mut encoded)
            .map_err(|fatal| Error::Failed(format!("block access list: {fatal:?}")))?;
        Some(
            bal::decode(&encoded)
                .map_err(|error| Error::Failed(format!("guest's block access list: {error}")))?,
        )
    } else {
        None
    };
    let post = post_state(&case.pre, &mut state)?;
    Ok(Outcome {
        status,
        gas_used: executed.gas_used,
        block_regular_gas: Some(block_gas.execution_gas_used),
        block_state_gas: Some(block_gas.state_gas_used),
        block_gas: block_gas.execution_gas_used.max(block_gas.state_gas_used),
        output: Some(output),
        logs,
        post,
        bal,
    })
}

/// The pre-state with the overlay applied: what the overlay read takes its current value,
/// a cleared account loses its stored slots, and live writes land on top.
fn post_state<'a>(pre: &World, state: &mut State<'a, Source<'a>>) -> Result<World, Error> {
    let mut post = pre.clone();
    let touched: Vec<(Address, Option<Option<Account>>)> = state.accounts().collect();
    for (address, value) in touched {
        match value {
            None => {}
            Some(None) => {
                post.remove(&address);
            }
            Some(Some(account)) => {
                let code = if account.code_hash == KECCAK_EMPTY {
                    Vec::new()
                } else {
                    state
                        .code(&account.code_hash)
                        .map_err(|error| Error::Failed(format!("code: {error:?}")))?
                        .to_vec()
                };
                let nonce = account
                    .nonce
                    .to_u64()
                    .ok_or_else(|| Error::Failed("nonce past 64 bits".into()))?;
                let cleared = state.storage_cleared(&address);
                let entry = post.entry(address).or_default();
                entry.nonce = nonce;
                entry.balance = account.balance;
                entry.code = code;
                if cleared {
                    entry.storage.clear();
                }
            }
        }
    }
    let writes: Vec<_> = state.storage_writes().collect();
    for (key, value) in writes {
        let Some(account) = post.get_mut(&key.address) else {
            continue;
        };
        if value.is_zero() {
            account.storage.remove(&key.key);
        } else {
            account.storage.insert(key.key, value);
        }
    }
    Ok(post)
}
