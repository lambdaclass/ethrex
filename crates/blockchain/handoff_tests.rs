//! The block warmer's results handed to execution give the same block as execution alone.
//!
//! Every case builds a block from signed transactions on a genesis of its own, then imports
//! it twice from that genesis: once on the path that collects a witness, which runs no warmer
//! and executes every transaction itself, and once on the pipeline, where execution takes the
//! warmer's result for each transaction whose reads still hold. Both imports check the
//! block's state root, receipts root, logs bloom and gas used against the header the payload
//! builder computed, so both succeeding means both reached the same values; the receipts are
//! compared directly too.

use crate::payload::{BuildPayloadArgs, create_payload};
use crate::vm::StoreVmDatabase;
use crate::{Blockchain, LAST_WARMER_METRICS, PrewarmedEntry};
use bytes::Bytes;
use ethrex_common::types::{
    AccountState, AuthorizationTuple, Block, ChainConfig, Code, CodeMetadata,
    DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, EIP2930Transaction, EIP7702Transaction,
    ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, LegacyTransaction, Receipt, Transaction,
    TxKind,
};
use ethrex_common::{Address, H160, H256, U256};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_levm::errors::DatabaseError;
use ethrex_rlp::structs::Encoder;
use ethrex_storage::{EngineType, Store};
use ethrex_vm::DynVmDatabase;
use ethrex_vm::backends::{CachingDatabase, LevmDatabase};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const CHAIN_ID: u64 = 3_503_995_874_084_926;
const GWEI: u64 = 1_000_000_000;
const FUNDS: u128 = 1_000_000_000_000_000_000_000;

// Contract code, assembled by hand.
const PUSH1: u8 = 0x60;
const PUSH20: u8 = 0x73;
const SLOAD: u8 = 0x54;
const SSTORE: u8 = 0x55;
const TLOAD: u8 = 0x5c;
const TSTORE: u8 = 0x5d;
const ADD: u8 = 0x01;
const CALLER: u8 = 0x33;
const BALANCE: u8 = 0x31;
const GAS: u8 = 0x5a;
const CALL: u8 = 0xf1;
const POP: u8 = 0x50;
const STOP: u8 = 0x00;
const REVERT: u8 = 0xfd;
const JUMPDEST: u8 = 0x5b;
const JUMPI: u8 = 0x57;
const DUP1: u8 = 0x80;
const PUSH2: u8 = 0x61;
const GT: u8 = 0x11;
const SELFDESTRUCT: u8 = 0xff;
const CALLVALUE: u8 = 0x34;
const COINBASE: u8 = 0x41;
const PUSH3: u8 = 0x62;
const SWAP1: u8 = 0x90;
const SUB: u8 = 0x03;
const DUP3: u8 = 0x82;
const SWAP2: u8 = 0x91;

/// The fee recipient of every block the cases build.
const BUILDER: u8 = 0xfe;

/// Increments storage slot 0.
fn counter_code() -> Bytes {
    Bytes::from(vec![PUSH1, 0, SLOAD, PUSH1, 1, ADD, PUSH1, 0, SSTORE, STOP])
}

/// Sends 1 wei to the caller and ignores whether that succeeded.
fn payer_code() -> Bytes {
    Bytes::from(vec![
        PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 1, CALLER, GAS, CALL, POP, STOP,
    ])
}

/// Stores `watched`'s balance in slot 1.
fn balance_reader_code(watched: Address) -> Bytes {
    let mut code = vec![PUSH20];
    code.extend_from_slice(watched.as_bytes());
    code.extend_from_slice(&[BALANCE, PUSH1, 1, SSTORE, STOP]);
    Bytes::from(code)
}

/// Writes slot 2 and reverts, so the write must be undone.
fn reverting_writer_code() -> Bytes {
    Bytes::from(vec![PUSH1, 7, PUSH1, 2, SSTORE, PUSH1, 0, PUSH1, 0, REVERT])
}

/// Calls `inner` (whose write reverts) and then writes slot 3.
fn outer_code(inner: Address) -> Bytes {
    let mut code = vec![PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH20];
    code.extend_from_slice(inner.as_bytes());
    code.extend_from_slice(&[GAS, CALL, POP, PUSH1, 1, PUSH1, 3, SSTORE, STOP]);
    Bytes::from(code)
}

/// Writes transient slot 0, reads it back and stores it in slot 4.
fn transient_code() -> Bytes {
    Bytes::from(vec![
        PUSH1, 5, PUSH1, 0, TSTORE, PUSH1, 0, TLOAD, PUSH1, 4, SSTORE, STOP,
    ])
}

/// Init code that destroys the contract being created, paying the caller.
fn create_and_destroy_init() -> Bytes {
    Bytes::from(vec![CALLER, SELFDESTRUCT])
}

/// Writes slots 0..300 (each to its own index): a transaction heavy enough for the warmer to
/// finish the block's later ones before execution reaches them.
fn heavy_loop_code() -> Bytes {
    Bytes::from(vec![
        PUSH1, 0,        // i
        JUMPDEST, // loop (offset 2)
        DUP1, DUP1, SSTORE, // slot i = i
        PUSH1, 1, ADD, // i + 1
        DUP1, PUSH2, 0x01, 0x2c, GT, // 300 > i + 1
        PUSH1, 2, JUMPI, STOP,
    ])
}

/// Counts down from `iterations` and stops: compute only, no state, 26 gas per iteration.
fn slow_loop_code(iterations: u32) -> Bytes {
    let [_, high, middle, low] = iterations.to_be_bytes();
    Bytes::from(vec![
        PUSH3, high, middle, low,      // counter
        JUMPDEST, // loop (offset 4)
        PUSH1, 1, SWAP1, SUB, // counter - 1
        DUP1, PUSH1, 4, JUMPI, // again while it is not zero
        STOP,
    ])
}

/// Forwards the call's value to the block's coinbase.
fn builder_tip_code() -> Bytes {
    Bytes::from(vec![
        PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 0, CALLVALUE, COINBASE, GAS, CALL, POP, STOP,
    ])
}

/// Writes slots 0..300 like `heavy_loop_code`, then forwards the call's value to the coinbase.
fn heavy_then_tip_code() -> Bytes {
    let mut code = heavy_loop_code().to_vec();
    code.pop(); // its STOP
    code.extend_from_slice(&builder_tip_code());
    Bytes::from(code)
}

/// Slots the storage walk reads.
const WALKED_SLOTS: u8 = 255;

/// Clears storage slot 0.
fn slot_clear_code() -> Bytes {
    Bytes::from(vec![PUSH1, 0, PUSH1, 0, SSTORE, STOP])
}

/// Sends the contract's balance to the caller: a self-destruct of a contract not created in
/// the same transaction moves only the balance.
fn self_destruct_code() -> Bytes {
    Bytes::from(vec![CALLER, SELFDESTRUCT])
}

/// Slots the guarded walk reads.
const GUARDED_SLOTS: u8 = 100;

/// Reads slots 0..GUARDED_SLOTS one after another and reverts on one that holds zero, as code
/// that requires a stored field to be set does.
fn guarded_walk_code() -> Bytes {
    Bytes::from(vec![
        PUSH1,
        0,        // i
        JUMPDEST, // loop (offset 2)
        DUP1,
        SLOAD, // slot i
        PUSH1,
        13,
        JUMPI, // to `ok` while slot i is not zero
        PUSH1,
        0,
        PUSH1,
        0,
        REVERT,
        JUMPDEST, // ok (offset 13)
        PUSH1,
        1,
        ADD, // i + 1
        DUP1,
        PUSH1,
        GUARDED_SLOTS,
        GT, // GUARDED_SLOTS > i + 1
        PUSH1,
        2,
        JUMPI,
        STOP,
    ])
}

/// A contract running `code` over storage slots 0..`slots`, each holding its index plus one.
fn walked(code: Bytes, slots: u8) -> GenesisAccount {
    GenesisAccount {
        storage: (0..slots)
            .map(|slot| (U256::from(slot), U256::from(slot) + 1))
            .collect(),
        ..contract(code, 0)
    }
}

/// Reads slots 0..WALKED_SLOTS one after another and stores their sum in slot 200: a light
/// transaction that walks existing storage, as a loop over a mapping does.
fn storage_walk_code() -> Bytes {
    Bytes::from(vec![
        PUSH1,
        0, // sum
        PUSH1,
        0,        // i
        JUMPDEST, // loop (offset 4)
        DUP1,
        SLOAD, // slot i
        DUP3,
        ADD,
        SWAP2,
        POP, // sum += slot i
        PUSH1,
        1,
        ADD, // i + 1
        DUP1,
        PUSH1,
        WALKED_SLOTS,
        GT, // WALKED_SLOTS > i + 1
        PUSH1,
        4,
        JUMPI,
        POP,
        PUSH1,
        200,
        SSTORE,
        STOP,
    ])
}

fn contract(code: Bytes, balance: u128) -> GenesisAccount {
    GenesisAccount {
        code,
        storage: BTreeMap::new(),
        balance: U256::from(balance),
        nonce: 1,
    }
}

fn funded(balance: u128) -> GenesisAccount {
    GenesisAccount {
        code: Bytes::new(),
        storage: BTreeMap::new(),
        balance: U256::from(balance),
        nonce: 0,
    }
}

fn addr(byte: u8) -> Address {
    H160::repeat_byte(byte)
}

/// A funded account that signs transactions, keeping its nonce.
struct Signer {
    key: SecretKey,
    address: Address,
    nonce: u64,
}

impl Signer {
    fn new(seed: u8) -> Self {
        let mut bytes = [seed; 32];
        bytes[31] = 1;
        let key = SecretKey::from_slice(&bytes).expect("a valid key");
        let public = PublicKey::from_secret_key(SECP256K1, &key).serialize_uncompressed();
        let address = Address::from_slice(&keccak_hash(&public[1..])[12..]);
        Self {
            key,
            address,
            nonce: 0,
        }
    }

    fn signature(&self, payload: &[u8]) -> (bool, U256, U256) {
        let message = Message::from_digest(keccak_hash(payload));
        let (recovery, bytes) = SECP256K1
            .sign_ecdsa_recoverable(&message, &self.key)
            .serialize_compact();
        (
            i32::from(recovery) == 1,
            U256::from_big_endian(&bytes[..32]),
            U256::from_big_endian(&bytes[32..]),
        )
    }

    fn sign(&self, mut tx: Transaction) -> Transaction {
        let (payload, _) = tx
            .signing_payload()
            .expect("a signable transaction")
            .expect("a transaction with a signature");
        let (parity, r, s) = self.signature(&payload);
        match &mut tx {
            Transaction::LegacyTransaction(tx) => {
                tx.v = U256::from(35 + CHAIN_ID * 2 + u64::from(parity));
                tx.r = r;
                tx.s = s;
            }
            Transaction::EIP2930Transaction(tx) => {
                tx.signature_y_parity = U256::from(u64::from(parity));
                tx.signature_r = r;
                tx.signature_s = s;
            }
            Transaction::EIP1559Transaction(tx) => {
                tx.signature_y_parity = U256::from(u64::from(parity));
                tx.signature_r = r;
                tx.signature_s = s;
            }
            Transaction::EIP7702Transaction(tx) => {
                tx.signature_y_parity = U256::from(u64::from(parity));
                tx.signature_r = r;
                tx.signature_s = s;
            }
            _ => unreachable!("not built here"),
        }
        tx
    }

    /// An EIP-1559 transaction; a higher `tip` puts it earlier in the block.
    fn send(
        &mut self,
        to: TxKind,
        value: u128,
        data: Bytes,
        gas_limit: u64,
        tip: u64,
    ) -> Transaction {
        let tx = EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce: self.nonce,
            max_priority_fee_per_gas: tip * GWEI,
            max_fee_per_gas: 10 * GWEI,
            gas_limit,
            to,
            value: U256::from(value),
            data,
            ..Default::default()
        };
        self.nonce += 1;
        self.sign(Transaction::EIP1559Transaction(tx))
    }

    fn call(&mut self, to: Address, data: Bytes, tip: u64) -> Transaction {
        self.send(TxKind::Call(to), 0, data, 200_000, tip)
    }

    fn legacy(&mut self, to: Address, value: u128) -> Transaction {
        let tx = LegacyTransaction {
            nonce: self.nonce,
            gas_price: U256::from(10 * GWEI),
            gas: 100_000,
            to: TxKind::Call(to),
            value: U256::from(value),
            data: Bytes::new(),
            v: U256::from(35 + CHAIN_ID * 2),
            ..Default::default()
        };
        self.nonce += 1;
        self.sign(Transaction::LegacyTransaction(tx))
    }

    fn access_list(&mut self, to: Address, slots: Vec<H256>) -> Transaction {
        let tx = EIP2930Transaction {
            chain_id: CHAIN_ID,
            nonce: self.nonce,
            gas_price: U256::from(10 * GWEI),
            gas_limit: 200_000,
            to: TxKind::Call(to),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: vec![(to, slots)],
            ..Default::default()
        };
        self.nonce += 1;
        self.sign(Transaction::EIP2930Transaction(tx))
    }

    /// Signs an EIP-7702 authorization delegating this account to `code_address`.
    fn authorization(&mut self, code_address: Address) -> AuthorizationTuple {
        let mut payload = vec![0x05];
        Encoder::new(&mut payload)
            .encode_field(&CHAIN_ID)
            .encode_field(&code_address)
            .encode_field(&self.nonce)
            .finish();
        let (parity, r, s) = self.signature(&payload);
        self.nonce += 1;
        AuthorizationTuple {
            chain_id: U256::from(CHAIN_ID),
            address: code_address,
            nonce: self.nonce - 1,
            y_parity: U256::from(u8::from(parity)),
            r_signature: r,
            s_signature: s,
        }
    }

    fn set_code(&mut self, to: Address, authorizations: Vec<AuthorizationTuple>) -> Transaction {
        let tx = EIP7702Transaction {
            chain_id: CHAIN_ID,
            nonce: self.nonce,
            max_priority_fee_per_gas: GWEI,
            max_fee_per_gas: 10 * GWEI,
            gas_limit: 300_000,
            to,
            value: U256::zero(),
            data: Bytes::new(),
            authorization_list: authorizations,
            ..Default::default()
        };
        self.nonce += 1;
        self.sign(Transaction::EIP7702Transaction(tx))
    }
}

fn genesis(accounts: impl IntoIterator<Item = (Address, GenesisAccount)>) -> Genesis {
    let path = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/execution-api.json"
    ));
    let mut genesis = Genesis::try_from(path).expect("the execution-api genesis");
    genesis.alloc.extend(accounts);
    genesis
}

async fn fresh(genesis: &Genesis) -> (Store, Blockchain) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut store = Store::new(dir.path(), EngineType::InMemory).expect("an in-memory store");
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("the genesis state");
    let blockchain = Blockchain::for_test_harness(store.clone());
    (store, blockchain)
}

/// Builds one block holding `txs` on a fresh copy of `genesis`.
async fn build_block(genesis: &Genesis, txs: &[Transaction]) -> Block {
    let (store, blockchain) = fresh(genesis).await;
    for tx in txs {
        blockchain
            .add_transaction_to_pool(tx.clone())
            .await
            .expect("the transaction is accepted by the pool");
    }
    let parent = store
        .get_block_header(0)
        .expect("a readable store")
        .expect("the genesis header");
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: addr(BUILDER),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template = create_payload(&args, &store, Bytes::new()).expect("a payload template");
    let built = blockchain.build_payload(template).expect("a built payload");
    assert_eq!(
        built.payload.body.transactions.len(),
        txs.len(),
        "every transaction must make it into the block"
    );
    built.payload
}

async fn receipts_of(store: &Store, block: &Block) -> Vec<Receipt> {
    // One read per index: once the in-memory store flushes its buffer, a read from index 0
    // returns only the receipts whose key starts with that index's full key, so a whole-block
    // read would depend on whether the flush happened yet.
    let mut receipts = Vec::with_capacity(block.body.transactions.len());
    for index in 0..block.body.transactions.len() as u64 {
        let mut receipt = store
            .get_receipts_for_block_from_index(&block.hash(), index, Some(1))
            .await
            .expect("the block's receipts");
        assert_eq!(receipt.len(), 1, "no receipt stored at index {index}");
        receipts.append(&mut receipt);
    }
    receipts
}

/// The warmer's counters for the last block this thread imported through the pipeline.
struct WarmerCounters(BTreeMap<String, String>);

impl WarmerCounters {
    fn last() -> Self {
        let line = LAST_WARMER_METRICS
            .with(|last| last.borrow().clone())
            .expect("the warmer's metrics for the block");
        Self(
            line.split_whitespace()
                .filter_map(|pair| pair.split_once('='))
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    }

    fn get(&self, name: &str) -> usize {
        self.0
            .get(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no counter {name} in {:?}", self.0))
    }
}

impl std::fmt::Debug for WarmerCounters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Reads the storage of `slow` as if each slot came from the disk, 100 us each.
struct SlowStorage {
    inner: Arc<dyn LevmDatabase>,
    slow: Address,
}

impl LevmDatabase for SlowStorage {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.inner.get_account_state(address)
    }
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        if address == self.slow {
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        self.inner.get_storage_value(address, key)
    }
    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        self.inner.get_block_hash(block_number)
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        self.inner.get_chain_config()
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        self.inner.get_account_code(code_hash)
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        self.inner.get_code_metadata(code_hash)
    }
    fn code_cache_budget_bytes(&self) -> u64 {
        self.inner.code_cache_budget_bytes()
    }
}

/// Imports `block` by execution alone and with the warmer's results handed to execution;
/// returns the warmer's counters. With `slow`, the pipeline import starts from a cache of the
/// parent state that the mempool prewarmer would have left, beneath which every read of
/// `slow`'s storage waits as on the disk.
async fn import_both_ways(
    genesis: &Genesis,
    block: &Block,
    slow: Option<Address>,
) -> WarmerCounters {
    let (store, blockchain) = fresh(genesis).await;
    blockchain
        .add_block_pipeline_with_witness(block.clone(), None)
        .expect("import by execution alone");
    let by_execution = receipts_of(&store, block).await;

    let (store, blockchain) = fresh(genesis).await;
    if let Some(slow) = slow {
        let parent = store
            .get_block_header(block.header.number - 1)
            .expect("a readable store")
            .expect("the parent header");
        let state = StoreVmDatabase::new(store.clone(), parent.clone()).expect("the parent state");
        let inner: Arc<dyn LevmDatabase> = Arc::new(Box::new(state) as DynVmDatabase);
        let cache: Arc<dyn LevmDatabase> = Arc::new(CachingDatabase::new(
            Arc::new(SlowStorage { inner, slow }),
            false,
        ));
        *blockchain.prewarmed.0.lock().expect("an unpoisoned slot") = Some(PrewarmedEntry {
            parent_hash: parent.hash(),
            fork: store.get_chain_config().fork(block.header.timestamp),
            cache,
        });
    }
    blockchain
        .add_block_pipeline(block.clone(), None)
        .expect("import with the warmer's results handed to execution");
    let with_handoff = receipts_of(&store, block).await;

    assert_eq!(by_execution.len(), block.body.transactions.len());
    assert_eq!(
        by_execution, with_handoff,
        "receipts differ between the two imports"
    );
    let counts = WarmerCounters::last();
    assert_eq!(
        counts.get("reused") + counts.get("rejected") + counts.get("missing"),
        block.body.transactions.len(),
        "every transaction is accounted for: {counts:?}"
    );
    counts
}

async fn check(genesis: &Genesis, txs: &[Transaction]) -> WarmerCounters {
    let block = build_block(genesis, txs).await;
    import_both_ways(genesis, &block, None).await
}

#[tokio::test]
async fn conflicting_transactions_and_sender_chains() {
    let counter = addr(0xc0);
    let mut a = Signer::new(1);
    let mut b = Signer::new(2);
    let mut c = Signer::new(3);
    let genesis = genesis([
        (counter, contract(counter_code(), 0)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
        (c.address, funded(FUNDS)),
    ]);
    // Three senders increment the same slot; the second and third results read a value the
    // first changed. One sender also sends a chain of three.
    let txs = vec![
        a.call(counter, Bytes::new(), 3),
        b.call(counter, Bytes::new(), 2),
        c.call(counter, Bytes::new(), 1),
        a.call(counter, Bytes::new(), 1),
        a.call(counter, Bytes::new(), 1),
    ];
    // The block is tiny, so how many results were ready in time is up to timing; the
    // equal receipts and roots are the contract.
    check(&genesis, &txs).await;
}

/// Iterations of the block's first transaction in the takeover cases: about 8.6 Mgas of
/// computation, which keeps execution busy far longer than the warmer needs for the rest.
const SLOW_ITERATIONS: u32 = 330_000;

/// The slow first transaction of the takeover cases: computation only, so nothing after it
/// depends on it, and every later result the warmer finishes while execution runs it holds.
fn slow_first(signer: &mut Signer, slow: Address) -> Transaction {
    signer.send(TxKind::Call(slow), 0, Bytes::new(), 9_000_000, 2)
}

#[tokio::test]
async fn independent_heavy_transactions() {
    let slow = addr(0xdf);
    let mut first = Signer::new(19);
    let mut signers: Vec<Signer> = (20..23).map(Signer::new).collect();
    let contracts: Vec<Address> = (0xe0..0xe3).map(addr).collect();
    let mut accounts: Vec<(Address, GenesisAccount)> = contracts
        .iter()
        .map(|address| (*address, contract(heavy_loop_code(), 0)))
        .collect();
    accounts.extend(signers.iter().map(|signer| (signer.address, funded(FUNDS))));
    accounts.push((slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)));
    accounts.push((first.address, funded(FUNDS)));
    let genesis = genesis(accounts);
    // Execution starts on a long computation; meanwhile the warmer runs the three senders
    // behind it, each writing 300 slots of its own contract (~6.6 Mgas, no shared state), so
    // results that are ready when execution reaches them still hold.
    let mut txs = vec![slow_first(&mut first, slow)];
    txs.extend(signers.iter_mut().zip(&contracts).map(|(signer, address)| {
        signer.send(TxKind::Call(*address), 0, Bytes::new(), 7_000_000, 1)
    }));
    // How many results are ready in time depends on how busy the test host is; the
    // identical block is the contract.
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn heavy_contract_call_ahead_of_readers() {
    let counter = addr(0xcc);
    let mut a = Signer::new(24);
    let mut b = Signer::new(25);
    let genesis = genesis([
        (counter, contract(counter_code(), 0)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
    ]);
    // A contract call with a gas limit heavy enough to discover up front while the store
    // reads cold, followed by a call that reads what it wrote.
    let txs = vec![
        a.send(TxKind::Call(counter), 0, Bytes::new(), 12_000_000, 2),
        b.call(counter, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn heavy_sender_warmed_apart() {
    let counter = addr(0xc1);
    let mut a = Signer::new(4);
    let genesis = genesis([
        (counter, contract(counter_code(), 0)),
        (a.address, funded(FUNDS)),
    ]);
    // Gas limits over an eighth of the block split the sender's group into units that run
    // against the parent state with the nonce check off.
    let txs: Vec<_> = (0..3)
        .map(|_| a.send(TxKind::Call(counter), 0, Bytes::new(), 6_000_000, 1))
        .collect();
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn balance_reads_against_payments() {
    let reader = addr(0xc2);
    let watched = addr(0xd0);
    let mut a = Signer::new(5);
    let mut b = Signer::new(6);
    let genesis = genesis([
        (reader, contract(balance_reader_code(watched), 0)),
        (watched, funded(1)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
    ]);
    // The payment runs first; the reader's warmed result read the old balance exactly.
    let txs = vec![
        a.send(TxKind::Call(watched), 100, Bytes::new(), 21_000, 3),
        b.call(reader, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn contract_that_cannot_pay_every_caller() {
    let payer = addr(0xc3);
    let mut a = Signer::new(7);
    let mut b = Signer::new(8);
    let genesis = genesis([
        (payer, contract(payer_code(), 1)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
    ]);
    // One wei pays the first caller; the second caller's transfer fails inside the call.
    let txs = vec![
        a.call(payer, Bytes::new(), 2),
        b.call(payer, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn value_to_an_account_the_block_brought_to_life() {
    let fresh_account = addr(0xd1);
    let mut a = Signer::new(9);
    let mut b = Signer::new(10);
    let genesis = genesis([(a.address, funded(FUNDS)), (b.address, funded(FUNDS))]);
    let txs = vec![
        a.send(TxKind::Call(fresh_account), 1, Bytes::new(), 21_000, 2),
        b.send(TxKind::Call(fresh_account), 1, Bytes::new(), 21_000, 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn write_undone_by_a_reverted_inner_call() {
    let inner = addr(0xc4);
    let outer = addr(0xc5);
    let mut a = Signer::new(11);
    let genesis = genesis([
        (inner, contract(reverting_writer_code(), 0)),
        (outer, contract(outer_code(inner), 0)),
        (a.address, funded(FUNDS)),
    ]);
    let txs = vec![
        a.call(outer, Bytes::new(), 1),
        a.call(inner, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn storage_cleared_and_an_existing_contract_destroyed() {
    let clearer = addr(0xca);
    let destroyed = addr(0xcb);
    let mut a = Signer::new(16);
    let mut b = Signer::new(17);
    let mut c = Signer::new(18);
    let genesis = genesis([
        (
            clearer,
            GenesisAccount {
                storage: BTreeMap::from([(U256::zero(), U256::one())]),
                ..contract(slot_clear_code(), 0)
            },
        ),
        (destroyed, contract(self_destruct_code(), 5)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
        (c.address, funded(FUNDS)),
    ]);
    // The first clear refunds gas, the second finds the slot already zero; the self-destructs
    // move the balance to their callers, the second finding none left.
    let txs = vec![
        a.call(clearer, Bytes::new(), 3),
        b.call(destroyed, Bytes::new(), 2),
        c.call(clearer, Bytes::new(), 1),
        a.call(destroyed, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn contract_created_and_destroyed_within_its_transaction() {
    let mut a = Signer::new(12);
    let counter = addr(0xc6);
    let genesis = genesis([
        (counter, contract(counter_code(), 0)),
        (a.address, funded(FUNDS)),
    ]);
    let txs = vec![
        a.send(TxKind::Create, 5, create_and_destroy_init(), 200_000, 2),
        a.call(counter, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn every_transaction_type_and_a_precompile_transfer() {
    let counter = addr(0xc7);
    let transient = addr(0xc8);
    let identity = addr(0x04);
    let mut a = Signer::new(13);
    let mut b = Signer::new(14);
    let mut authority = Signer::new(15);
    let genesis = genesis([
        (counter, contract(counter_code(), 0)),
        (transient, contract(transient_code(), 0)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
        (authority.address, funded(FUNDS)),
    ]);
    let delegation = authority.authorization(counter);
    let txs = vec![
        a.legacy(b.address, 1),
        a.access_list(counter, vec![H256::zero()]),
        a.call(transient, Bytes::new(), 1),
        b.set_code(authority.address, vec![delegation]),
        b.send(TxKind::Call(identity), 1, Bytes::new(), 50_000, 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn payments_to_the_block_builder() {
    let tipper = addr(0xc8);
    let reader = addr(0xc9);
    let mut a = Signer::new(30);
    let mut b = Signer::new(31);
    let mut c = Signer::new(32);
    let mut d = Signer::new(33);
    let genesis = genesis([
        (tipper, contract(builder_tip_code(), 0)),
        (reader, contract(balance_reader_code(addr(BUILDER)), 0)),
        (a.address, funded(FUNDS)),
        (b.address, funded(FUNDS)),
        (c.address, funded(FUNDS)),
        (d.address, funded(FUNDS)),
    ]);
    // Two senders tip the builder through a contract and one pays it directly: each result
    // credits a coinbase whose balance every earlier transaction's fee has moved. The last
    // reads the coinbase's exact balance, which no warmed result may carry.
    let txs = vec![
        a.send(TxKind::Call(tipper), 1_000, Bytes::new(), 200_000, 4),
        b.send(TxKind::Call(addr(BUILDER)), 2_000, Bytes::new(), 21_000, 3),
        c.send(TxKind::Call(tipper), 3_000, Bytes::new(), 200_000, 2),
        d.call(reader, Bytes::new(), 1),
    ];
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn heavy_transactions_tipping_the_builder() {
    let slow = addr(0xaf);
    let mut first = Signer::new(39);
    let mut signers: Vec<Signer> = (40..43).map(Signer::new).collect();
    let contracts: Vec<Address> = (0xb0..0xb3).map(addr).collect();
    let mut accounts: Vec<(Address, GenesisAccount)> = contracts
        .iter()
        .map(|address| (*address, contract(heavy_then_tip_code(), 0)))
        .collect();
    accounts.extend(signers.iter().map(|signer| (signer.address, funded(FUNDS))));
    accounts.push((slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)));
    accounts.push((first.address, funded(FUNDS)));
    // The builder already exists, as on mainnet: paying an account that does not exist yet
    // costs more gas once an earlier fee has created it, so such a result is never kept.
    accounts.push((addr(BUILDER), funded(1)));
    let genesis = genesis(accounts);
    // As `independent_heavy_transactions`, but each transaction behind the
    // slow one ends by paying the builder. A warmed result that touched the coinbase is not
    // kept, so execution runs these itself; the block must come out the same.
    let mut txs = vec![slow_first(&mut first, slow)];
    txs.extend(signers.iter_mut().zip(&contracts).map(|(signer, address)| {
        signer.send(TxKind::Call(*address), 1_000, Bytes::new(), 7_000_000, 1)
    }));
    check(&genesis, &txs).await;
}

#[tokio::test]
async fn light_transaction_walking_storage() {
    let slow = addr(0x9f);
    let walker = addr(0x9e);
    let mut first = Signer::new(49);
    let mut reader = Signer::new(50);
    let walked = GenesisAccount {
        storage: (0..WALKED_SLOTS)
            .map(|slot| (U256::from(slot), U256::from(slot) + 1))
            .collect(),
        ..contract(storage_walk_code(), 0)
    };
    let genesis = genesis([
        (slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)),
        (walker, walked),
        (first.address, funded(FUNDS)),
        (reader.address, funded(FUNDS)),
    ]);
    // A first block warms the walk through discovery passes, whose fetches from memory tell the
    // warmer that reads are cheap, as on a node whose store is warm. The walk behind the slow
    // transaction is then warmed ahead, by discovery or by its unit's direct run.
    check(
        &genesis,
        &[reader.send(TxKind::Call(walker), 0, Bytes::new(), 1_000_000, 1)],
    )
    .await;
    reader.nonce = 0;
    // Behind the slow transaction, a light one reads 255 slots one after another, and its
    // result is handed over.
    let txs = vec![
        slow_first(&mut first, slow),
        reader.send(TxKind::Call(walker), 0, Bytes::new(), 1_000_000, 1),
    ];
    // How many results are ready in time depends on how busy the test host is; the
    // identical block is the contract.
    check(&genesis, &txs).await;
}

/// Builds a block whose first transactions keep execution busy while a later one walks
/// `walker`'s storage, then imports it with that storage slow beneath a prewarmed cache.
async fn check_slow_walk(walker: Address, walked: GenesisAccount, seed: u8) -> WarmerCounters {
    let slow = addr(0x8f);
    let mut first = Signer::new(seed);
    let mut second = Signer::new(seed + 1);
    let mut reader = Signer::new(seed + 2);
    let genesis = genesis([
        (slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)),
        (walker, walked),
        (first.address, funded(FUNDS)),
        (second.address, funded(FUNDS)),
        (reader.address, funded(FUNDS)),
    ]);
    // Two slow transactions keep execution away from the walk while its warming hands off.
    let txs = vec![
        slow_first(&mut first, slow),
        slow_first(&mut second, slow),
        reader.send(TxKind::Call(walker), 0, Bytes::new(), 1_000_000, 1),
    ];
    let block = build_block(&genesis, &txs).await;
    import_both_ways(&genesis, &block, Some(walker)).await
}

#[tokio::test]
async fn a_slow_storage_walk_is_handed_to_discovery() {
    // On a block the mempool prewarmer warmed, units run no discovery of their own; the walk
    // waits on the disk slot after slot, so its unit is handed to discovery, which finds the
    // rest of its slots in one pass.
    let walker = addr(0x8e);
    let counts = check_slow_walk(walker, walked(storage_walk_code(), WALKED_SLOTS), 60).await;
    assert!(
        counts.get("tier2_handoffs") > 0,
        "the walk is handed to discovery: {counts:?}"
    );
}

#[tokio::test]
async fn a_walk_that_fails_on_a_zero_slot_is_handed_to_discovery() {
    // The walk reverts on a slot that reads as zero, as a missing slot does in the first pass:
    // the next pass reads missing slots as one, and the walk runs to its end.
    let walker = addr(0x8d);
    let counts = check_slow_walk(walker, walked(guarded_walk_code(), GUARDED_SLOTS), 63).await;
    assert!(
        counts.get("tier2_handoffs") > 0,
        "the walk is handed to discovery: {counts:?}"
    );
}

/// Stores the contract's own balance in slot 0, unless called with value.
fn self_balance_code() -> Bytes {
    // SELFBALANCE.
    const SELFBAL: u8 = 0x47;
    Bytes::from(vec![
        CALLVALUE, PUSH1, 9, JUMPI, SELFBAL, PUSH1, 0, SSTORE, STOP, JUMPDEST, STOP,
    ])
}

/// Pays `amount` wei (below 256) to the caller, unless called with value.
fn pay_caller_code(amount: u8) -> Bytes {
    Bytes::from(vec![
        CALLVALUE, PUSH1, 18, JUMPI, PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, 0, PUSH1, amount, CALLER,
        GAS, CALL, POP, JUMPDEST, STOP,
    ])
}

/// An account delegating to `target` under EIP-7702.
fn delegated(target: Address, balance: u128) -> GenesisAccount {
    let mut code = vec![0xef, 0x01, 0x00];
    code.extend_from_slice(target.as_bytes());
    GenesisAccount {
        code: Bytes::from(code),
        ..funded(balance)
    }
}

#[tokio::test]
async fn senders_paid_earlier_in_the_block() {
    let slow = addr(0x7f);
    let counter = addr(0x7e);
    let mut first = Signer::new(70);
    let mut payer = Signer::new(71);
    let mut paid = Signer::new(72);
    let mut chain = Signer::new(73);
    let genesis = genesis([
        (slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)),
        (counter, contract(counter_code(), 0)),
        (first.address, funded(FUNDS)),
        (payer.address, funded(FUNDS)),
        (paid.address, funded(FUNDS)),
        (chain.address, funded(FUNDS)),
    ]);
    // Behind a slow first transaction, two senders are paid before their own transactions run.
    // Every result the warmer has ready holds: the senders' balances moved by credits only.
    let txs = vec![
        first.send(TxKind::Call(slow), 0, Bytes::new(), 9_000_000, 4),
        payer.send(TxKind::Call(paid.address), 1_000, Bytes::new(), 21_000, 3),
        payer.send(TxKind::Call(chain.address), 1_000, Bytes::new(), 21_000, 3),
        paid.send(TxKind::Call(counter), 0, Bytes::new(), 200_000, 2),
        chain.send(TxKind::Call(addr(0x7d)), 5, Bytes::new(), 21_000, 1),
        chain.send(TxKind::Call(addr(0x7d)), 5, Bytes::new(), 21_000, 1),
    ];
    let counts = check(&genesis, &txs).await;
    assert_eq!(counts.get("rejected"), 0, "{counts:?}");
}

#[tokio::test]
async fn a_delegated_sender_and_a_contract_paying_out() {
    let slow = addr(0x7c);
    let reader = addr(0x7b);
    let pay = addr(0x7a);
    let mut first = Signer::new(74);
    let mut payer = Signer::new(75);
    let mut asking = Signer::new(76);
    let mut delegating = Signer::new(77);
    let genesis = genesis([
        (slow, contract(slow_loop_code(SLOW_ITERATIONS), 0)),
        (reader, contract(self_balance_code(), 0)),
        (pay, contract(pay_caller_code(100), 150)),
        (first.address, funded(FUNDS)),
        (payer.address, funded(FUNDS)),
        (asking.address, funded(FUNDS)),
        (delegating.address, delegated(reader, FUNDS)),
    ]);
    // A delegated sender is paid, then calls itself and stores its own balance; a contract
    // holding 150 pays 100 to one caller and cannot pay the next.
    let txs = vec![
        first.send(TxKind::Call(slow), 0, Bytes::new(), 9_000_000, 4),
        payer.send(
            TxKind::Call(delegating.address),
            1_000,
            Bytes::new(),
            100_000,
            3,
        ),
        payer.send(TxKind::Call(pay), 0, Bytes::new(), 100_000, 3),
        delegating.send(
            TxKind::Call(delegating.address),
            0,
            Bytes::new(),
            100_000,
            2,
        ),
        asking.send(TxKind::Call(pay), 0, Bytes::new(), 100_000, 2),
    ];
    check(&genesis, &txs).await;
}
