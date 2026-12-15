//! One transaction on an in-memory pre-state, for the call, create and memory tests: its sender
//! needs no secret key, because the signature's `r` is secp256k1's generator x and `s` is 1,
//! which recover to some key for any signing hash; the sender is whoever that is, funded.

#![allow(dead_code)]

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::execution::{self, BlockEnv, BlockGas, Executed, TxError};
use evm::fork::Amsterdam;
use evm::interpreter::Pool;
use evm::logs::Logs;
use evm::state::{Account, SlotKey, State, StateError, StateSource};
use primitives::{Address, B256, U256, rlp};

/// The pre-state: accounts with their code, slots by account and key.
#[derive(Default)]
pub struct Source {
    accounts: BTreeMap<Address, Account>,
    codes: BTreeMap<B256, &'static [u8]>,
    storage: BTreeMap<SlotKey, U256>,
}

impl Source {
    pub fn account(&mut self, address: Address, balance: U256, code: &[u8]) -> &mut Self {
        let code: &'static [u8] = Box::leak(code.to_vec().into_boxed_slice());
        let code_hash = HostCrypto.keccak256(code);
        self.codes.insert(code_hash, code);
        self.accounts.insert(
            address,
            Account {
                nonce: U256::ONE,
                balance,
                code_hash,
            },
        );
        self
    }

    pub fn slot(&mut self, address: Address, key: u64, value: u64) -> &mut Self {
        let key = SlotKey {
            address,
            key: B256(U256::from_u64(key).to_be_bytes()),
        };
        self.storage.insert(key, U256::from_u64(value));
        self
    }
}

impl StateSource<'static> for Source {
    fn account<C: Crypto>(
        &mut self,
        address: &Address,
        _: &C,
    ) -> Result<Option<Account>, StateError> {
        Ok(self.accounts.get(address).copied())
    }

    fn storage<C: Crypto>(
        &mut self,
        address: &Address,
        key: &B256,
        _: &C,
    ) -> Result<U256, StateError> {
        let key = SlotKey {
            address: *address,
            key: *key,
        };
        Ok(self.storage.get(&key).copied().unwrap_or(U256::ZERO))
    }

    fn code(&mut self, code_hash: &B256) -> Result<&'static [u8], StateError> {
        self.codes
            .get(code_hash)
            .copied()
            .ok_or(StateError::MissingCode)
    }
}

/// The x coordinate of secp256k1's generator.
const GENERATOR_X: [u8; 32] = [
    0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07,
    0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
];

/// A type-2 transaction at fee 7 (the block's base fee) and its sender.
pub fn transaction(to: Option<&Address>, gas: u64, value: u64, data: &[u8]) -> (Vec<u8>, Address) {
    for parity in [0u64, 1] {
        let mut payload = Vec::new();
        for number in [1u64, 0, 0, 7, gas] {
            rlp::write_u64(&mut payload, number);
        }
        rlp::write_bytes(&mut payload, to.map_or(&[][..], |to| &to.0));
        rlp::write_u64(&mut payload, value);
        rlp::write_bytes(&mut payload, data);
        rlp::write_list_header(&mut payload, 0);
        rlp::write_u64(&mut payload, parity);
        rlp::write_u256(&mut payload, &U256::from_be_bytes(&GENERATOR_X));
        rlp::write_u64(&mut payload, 1);
        let mut raw = vec![0x02];
        rlp::write_list_header(&mut raw, payload.len());
        raw.extend_from_slice(&payload);
        let sender = evm::transaction::decode_transaction(&raw)
            .ok()
            .and_then(|tx| evm::transaction::recover_sender(&tx, &HostCrypto));
        if let Some(sender) = sender {
            return (raw, sender);
        }
    }
    panic!("no parity recovers");
}

pub fn block_env() -> BlockEnv<'static> {
    BlockEnv {
        chain_id: U256::ONE,
        coinbase: Address([0xcb; 20]),
        number: 1,
        timestamp: 1_000,
        prev_randao: B256::ZERO,
        gas_limit: 60_000_000,
        base_fee_per_gas: U256::from_u64(7),
        excess_blob_gas: 0,
        blob_base_fee: Some(U256::ONE),
        slot_number: 1,
        block_hashes: &[],
    }
}

/// A transaction that ran, with the state, the logs and the frame pool it ran on.
pub struct Run {
    pub executed: Result<Executed, TxError>,
    pub state: State<'static, Source>,
    pub logs: Logs,
    pub pool: Pool,
    pub sender: Address,
}

impl Run {
    pub fn slot(&mut self, address: Address, key: u64) -> U256 {
        self.state
            .storage(
                &address,
                &B256(U256::from_u64(key).to_be_bytes()),
                &HostCrypto,
            )
            .unwrap()
    }

    pub fn account(&mut self, address: Address) -> Option<Account> {
        self.state.account(&address, &HostCrypto).unwrap()
    }

    pub fn code(&mut self, address: Address) -> Vec<u8> {
        let hash = self
            .account(address)
            .map_or(KECCAK_EMPTY, |account| account.code_hash);
        self.state.code(&hash).unwrap().to_vec()
    }
}

/// Runs a transaction to `to` (a creation when `None`) on `source`, its sender funded.
pub fn run(mut source: Source, to: Option<&Address>, gas: u64, value: u64, data: &[u8]) -> Run {
    let (raw, sender) = transaction(to, gas, value, data);
    source.account(sender, U256::from_u64(u64::MAX), &[]);
    source.accounts.get_mut(&sender).unwrap().nonce = U256::ZERO;
    run_on(source, &raw, sender)
}

/// Runs transactions `(to, gas, value, data)` one after the other as one block's, on one
/// overlay and one frame pool, each from its own funded sender; returns how each ended.
pub fn run_block(
    mut source: Source,
    transactions: &[(Option<Address>, u64, u64, Vec<u8>)],
) -> Vec<Result<Executed, TxError>> {
    let signed: Vec<(Vec<u8>, Address)> = transactions
        .iter()
        .map(|(to, gas, value, data)| transaction(to.as_ref(), *gas, *value, data))
        .collect();
    for (_, sender) in &signed {
        source.account(*sender, U256::from_u64(u64::MAX), &[]);
        source.accounts.get_mut(sender).unwrap().nonce = U256::ZERO;
    }
    let mut state = State::new(source, 64, 64);
    let mut logs = Logs::new();
    let mut pool = Pool::default();
    let mut block_gas = BlockGas::default();
    let mut env = block_env();
    env.gas_limit = 200_000_000;
    signed
        .iter()
        .enumerate()
        .map(|(index, (raw, _))| {
            execution::process_transaction::<Amsterdam, _, _>(
                &mut state,
                &env,
                &mut block_gas,
                &mut logs,
                &mut pool,
                index,
                raw,
                &HostCrypto,
            )
        })
        .collect()
}

pub fn run_on(source: Source, raw: &[u8], sender: Address) -> Run {
    let mut state = State::new(source, 64, 64);
    let mut logs = Logs::new();
    let mut pool = Pool::default();
    let executed = execution::process_transaction::<Amsterdam, _, _>(
        &mut state,
        &block_env(),
        &mut BlockGas::default(),
        &mut logs,
        &mut pool,
        0,
        raw,
        &HostCrypto,
    );
    Run {
        executed,
        state,
        logs,
        pool,
        sender,
    }
}
