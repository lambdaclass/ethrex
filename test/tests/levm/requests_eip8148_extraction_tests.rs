//! EIP-8148 set sweep threshold request tests.
//!
//! The predeploy tests run the runtime code and initial storage that
//! `fixtures/genesis/l1-hegota.json` ships through LEVM: user calls that read the
//! fee or add a request, and system calls that dequeue requests. The extraction
//! tests drive `extract_all_requests_levm`: from Hegota, after the EIP-8483
//! registrations, a block makes one system call to the predeploy and appends its
//! output as a request of type 0x07. Missing code or a failed call invalidates
//! the block.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, NativeCrypto, U256,
    constants::{EMPTY_TRIE_HASH, SYSTEM_ADDRESS},
    types::{
        Account, AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, EIP1559Transaction,
        Genesis, GenesisAccount, Transaction, TxKind,
        requests::{EncodedRequests, Requests, compute_requests_hash},
    },
};
use ethrex_crypto::Crypto;
use ethrex_levm::{
    db::{Database, gen_db::GeneralizedDatabase},
    environment::{EVMConfig, Environment},
    errors::{DatabaseError, ExecutionReport, TxResult},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::EvmError;
use ethrex_vm::backends::levm::{extract_all_requests_levm, generic_system_contract_levm};
use ethrex_vm::system_contracts::{
    BUILDER_DEPOSIT_CONTRACT_ADDRESS, BUILDER_EXIT_CONTRACT_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS,
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
};
use rustc_hash::FxHashMap;
use std::sync::{Arc, LazyLock};

// ==================== Spec constants ====================

const EXCESS_SLOT: u64 = 0;
const COUNT_SLOT: u64 = 1;
const QUEUE_HEAD_SLOT: u64 = 2;
const QUEUE_TAIL_SLOT: u64 = 3;
const QUEUE_STORAGE_OFFSET: u64 = 4;
const MAX_REQUESTS_PER_BLOCK: usize = 16;
const TARGET_REQUESTS_PER_BLOCK: u64 = 2;
const MIN_REQUEST_FEE: u64 = 1;
const FEE_UPDATE_FRACTION: u64 = 17;
const EXCESS_INHIBITOR: U256 = U256::MAX;

/// `source_address (20) ++ validator_pubkey (48) ++ threshold (8)`.
const RECORD_LENGTH: usize = 76;

// ==================== Test Database ====================

/// In-memory DB for these tests. Unlike the shared `test_db`, this one carries a
/// configurable `ChainConfig` so the Hegota fork gate can be toggled.
struct TestDatabase {
    accounts: FxHashMap<Address, Account>,
    chain_config: ChainConfig,
}

impl TestDatabase {
    fn new(chain_config: ChainConfig) -> Self {
        Self {
            accounts: FxHashMap::default(),
            chain_config,
        }
    }

    fn with_account(mut self, address: Address, account: Account) -> Self {
        self.accounts.insert(address, account);
        self
    }
}

impl Database for TestDatabase {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .map(|acc| AccountState {
                nonce: acc.info.nonce,
                balance: acc.info.balance,
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: acc.info.code_hash,
            })
            .unwrap_or_default())
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .and_then(|acc| acc.storage.get(&key).copied())
            .unwrap_or_default())
    }

    fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(self.chain_config)
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        for acc in self.accounts.values() {
            if acc.info.code_hash == code_hash {
                return Ok(acc.code.clone());
            }
        }
        Ok(Code::default())
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        for acc in self.accounts.values() {
            if acc.info.code_hash == code_hash {
                return Ok(CodeMetadata {
                    length: acc.code.len() as u64,
                });
            }
        }
        Ok(CodeMetadata { length: 0 })
    }
}

// ==================== Helpers ====================

const SWEEP: Address = SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS.address;

/// Halts successfully with empty output.
const STOP_BYTECODE: [u8; 1] = [0x00];

/// PUSH0 PUSH0 REVERT.
const REVERT_BYTECODE: [u8; 3] = [0x5f, 0x5f, 0xfd];

/// Returns the one byte 0xaa: PUSH1 0xaa PUSH0 MSTORE8 PUSH1 1 PUSH0 RETURN.
const RETURN_AA_BYTECODE: [u8; 8] = [0x60, 0xaa, 0x5f, 0x53, 0x60, 0x01, 0x5f, 0xf3];

/// Returns the one byte 0xbb.
const RETURN_BB_BYTECODE: [u8; 8] = [0x60, 0xbb, 0x5f, 0x53, 0x60, 0x01, 0x5f, 0xf3];

/// Returns what the system call looks like from inside: the caller (20 bytes),
/// the calldata size (32 bytes) and the gas left (32 bytes).
const CALL_PROBE_BYTECODE: [u8; 16] = [
    0x33, 0x5f, 0x52, // MSTORE(0, CALLER)
    0x36, 0x60, 0x20, 0x52, // MSTORE(32, CALLDATASIZE)
    0x5a, 0x60, 0x40, 0x52, // MSTORE(64, GAS)
    0x60, 0x54, 0x60, 0x0c, 0xf3, // RETURN(12, 84)
];

/// Gas for a user call, under the EIP-7825 transaction gas cap.
const USER_GAS_LIMIT: u64 = 5_000_000;

/// Senders funded in every test database.
const FUNDED_SENDERS: u8 = 32;

/// The predeploy account the Hegota genesis allocates: runtime code, nonce and
/// the `EXCESS_INHIBITOR` in the excess slot.
static GENESIS_SWEEP_PREDEPLOY: LazyLock<GenesisAccount> = LazyLock::new(|| {
    let genesis: Genesis =
        serde_json::from_str(include_str!("../../../fixtures/genesis/l1-hegota.json"))
            .expect("parse the Hegota genesis");
    genesis
        .alloc
        .get(&SWEEP)
        .cloned()
        .expect("the Hegota genesis allocates the EIP-8148 predeploy")
});

fn account(code: &[u8], nonce: u64, balance: U256, storage: FxHashMap<H256, U256>) -> Account {
    Account::new(
        balance,
        Code::from_bytecode(Bytes::copy_from_slice(code), &NativeCrypto),
        nonce,
        storage,
    )
}

fn genesis_sweep_predeploy() -> Account {
    let genesis = &*GENESIS_SWEEP_PREDEPLOY;
    let storage = genesis
        .storage
        .iter()
        .map(|(key, value)| (H256(key.to_big_endian()), *value))
        .collect();
    account(&genesis.code, genesis.nonce, genesis.balance, storage)
}

fn sender(index: u8) -> Address {
    Address::from_low_u64_be(0x5e9d_e400 + u64::from(index))
}

fn header() -> BlockHeader {
    BlockHeader {
        number: 1,
        timestamp: 0,
        gas_limit: 60_000_000,
        ..Default::default()
    }
}

fn chain_config(hegota_time: Option<u64>) -> ChainConfig {
    ChainConfig {
        prague_time: Some(0),
        amsterdam_time: Some(0),
        hegota_time,
        ..Default::default()
    }
}

/// A database with every request predeploy, funded senders, `sweep` at the
/// EIP-8148 address and `validator_code` / `builder_code` at the EIP-8483 ones.
fn db_with(
    hegota_time: Option<u64>,
    sweep: Account,
    validator_code: &[u8],
    builder_code: &[u8],
) -> GeneralizedDatabase {
    let predeploy = |code: &[u8]| account(code, 1, U256::zero(), FxHashMap::default());
    let mut test_db = TestDatabase::new(chain_config(hegota_time))
        .with_account(
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(&STOP_BYTECODE),
        )
        .with_account(
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(&STOP_BYTECODE),
        )
        .with_account(
            BUILDER_DEPOSIT_CONTRACT_ADDRESS.address,
            predeploy(&STOP_BYTECODE),
        )
        .with_account(
            BUILDER_EXIT_CONTRACT_ADDRESS.address,
            predeploy(&STOP_BYTECODE),
        )
        .with_account(
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(validator_code),
        )
        .with_account(
            BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(builder_code),
        )
        .with_account(SWEEP, sweep);
    for index in 0..FUNDED_SENDERS {
        test_db = test_db.with_account(
            sender(index),
            account(
                &[],
                0,
                U256::from(10).pow(U256::from(18)),
                FxHashMap::default(),
            ),
        );
    }
    GeneralizedDatabase::new(Arc::new(test_db))
}

/// A Hegota database whose EIP-8148 predeploy is the one the genesis ships.
fn hegota_db() -> GeneralizedDatabase {
    db_with(
        Some(0),
        genesis_sweep_predeploy(),
        &STOP_BYTECODE,
        &STOP_BYTECODE,
    )
}

fn slot(db: &mut GeneralizedDatabase, index: u64) -> U256 {
    db.get_account(SWEEP).expect("load the predeploy");
    db.storage_value(SWEEP, H256::from_low_u64_be(index))
        .expect("read a predeploy slot")
}

/// A transaction from `from` to the predeploy, executed on `db`.
fn user_call(
    db: &mut GeneralizedDatabase,
    from: Address,
    calldata: &[u8],
    value: u64,
) -> ExecutionReport {
    let header = header();
    let chain_config = db.store.get_chain_config().expect("chain config");
    let env = Environment {
        origin: from,
        gas_limit: USER_GAS_LIMIT,
        config: EVMConfig::new_from_chain_config(&chain_config, &header),
        block_number: header.number,
        timestamp: header.timestamp,
        block_gas_limit: header.gas_limit,
        tx_max_fee_per_gas: Some(U256::zero()),
        tx_max_priority_fee_per_gas: Some(U256::zero()),
        disable_nonce_check: true,
        ..Default::default()
    };
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        to: TxKind::Call(SWEEP),
        value: U256::from(value),
        data: Bytes::copy_from_slice(calldata),
        gas_limit: USER_GAS_LIMIT,
        ..Default::default()
    });
    VM::new(
        env,
        db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("build the VM")
    .execute()
    .expect("execute the call")
}

/// A system call to the predeploy with `calldata`, as the block makes it.
fn system_call(db: &mut GeneralizedDatabase, calldata: &[u8]) -> ExecutionReport {
    let report = generic_system_contract_levm(
        &header(),
        Bytes::copy_from_slice(calldata),
        db,
        SWEEP,
        SYSTEM_ADDRESS,
        VMType::L1,
        &NativeCrypto,
    )
    .expect("system call");
    assert!(
        matches!(report.result, TxResult::Success),
        "the system call failed: {:?}",
        report.result
    );
    report
}

/// The fee getter: a user call with empty calldata and no value.
fn fee(db: &mut GeneralizedDatabase) -> U256 {
    let report = user_call(db, sender(0), &[], 0);
    assert!(
        matches!(report.result, TxResult::Success),
        "the fee getter failed: {:?}",
        report.result
    );
    assert_eq!(report.output.len(), 32);
    U256::from_big_endian(&report.output)
}

/// `fake_exponential` and `get_fee` from the EIP pseudocode.
fn expected_fee(excess: u64) -> U256 {
    let (factor, numerator, denominator) = (
        U256::from(MIN_REQUEST_FEE),
        U256::from(excess),
        U256::from(FEE_UPDATE_FRACTION),
    );
    let mut i = U256::one();
    let mut output = U256::zero();
    let mut numerator_accum = factor * denominator;
    while !numerator_accum.is_zero() {
        output += numerator_accum;
        numerator_accum = (numerator_accum * numerator) / (denominator * i);
        i += U256::one();
    }
    output / denominator
}

/// `update_excess_set_sweep_threshold_requests` from the EIP pseudocode, for a
/// system call with empty calldata.
fn expected_excess(previous_excess: U256, count: u64) -> U256 {
    let previous_excess = if previous_excess == EXCESS_INHIBITOR {
        U256::zero()
    } else {
        previous_excess
    };
    let total = previous_excess + U256::from(count);
    if total > U256::from(TARGET_REQUESTS_PER_BLOCK) {
        total - U256::from(TARGET_REQUESTS_PER_BLOCK)
    } else {
        U256::zero()
    }
}

struct SweepRequest {
    source: Address,
    pubkey: [u8; 48],
    threshold: u64,
}

impl SweepRequest {
    /// A request from `sender(index)`. The pubkey bytes differ from each other
    /// and between requests, and no threshold reads the same in both byte
    /// orders, so a swapped field or a missed byte-order flip shows up.
    fn new(index: u8) -> Self {
        Self {
            source: sender(index),
            pubkey: std::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ index.wrapping_mul(0x35)),
            threshold: 0x0102_0304_0506_0708 + (u64::from(index) << 56),
        }
    }

    /// The 56-byte input: pubkey ++ big-endian threshold.
    fn calldata(&self) -> Vec<u8> {
        [&self.pubkey[..], &self.threshold.to_be_bytes()].concat()
    }

    /// The LOG0 data: source ++ pubkey ++ big-endian threshold.
    fn log_data(&self) -> Vec<u8> {
        [
            self.source.as_bytes(),
            &self.pubkey[..],
            &self.threshold.to_be_bytes(),
        ]
        .concat()
    }

    /// The SSZ record the system call returns: source ++ pubkey ++
    /// little-endian threshold.
    fn ssz(&self) -> Vec<u8> {
        [
            self.source.as_bytes(),
            &self.pubkey[..],
            &self.threshold.to_le_bytes(),
        ]
        .concat()
    }

    fn add(&self, db: &mut GeneralizedDatabase, value: u64) -> ExecutionReport {
        user_call(db, self.source, &self.calldata(), value)
    }
}

/// Enqueues `requests`, each paying `value`, and asserts each succeeds.
fn enqueue(db: &mut GeneralizedDatabase, requests: &[SweepRequest], value: u64) {
    for request in requests {
        let report = request.add(db, value);
        assert!(
            matches!(report.result, TxResult::Success),
            "adding a request failed: {:?}",
            report.result
        );
    }
}

/// The block's first system call, which clears the genesis `EXCESS_INHIBITOR`.
fn activate(db: &mut GeneralizedDatabase) {
    system_call(db, &[]);
    assert_eq!(slot(db, EXCESS_SLOT), U256::zero());
}

fn is_revert(report: &ExecutionReport) -> bool {
    matches!(report.result, TxResult::Revert(_))
}

fn extract(db: &mut GeneralizedDatabase) -> Result<Vec<Requests>, EvmError> {
    extract_all_requests_levm(&[], db, &header(), VMType::L1, &NativeCrypto)
}

// ==================== Genesis ====================

#[test]
fn the_genesis_files_ship_the_predeploy_with_the_inhibitor_set() {
    let genesis = &*GENESIS_SWEEP_PREDEPLOY;
    assert_eq!(genesis.code.len(), 544);
    assert_eq!(genesis.nonce, 1);
    assert_eq!(genesis.balance, U256::zero());
    assert_eq!(
        genesis.storage.get(&U256::from(EXCESS_SLOT)),
        Some(&EXCESS_INHIBITOR)
    );

    // The native-rollup genesis carries the same runtime, with empty storage.
    let native: Genesis =
        serde_json::from_str(include_str!("../../../fixtures/genesis/l1_native.json"))
            .expect("parse the native-rollup genesis");
    let native_predeploy = native
        .alloc
        .get(&SWEEP)
        .expect("the native-rollup genesis allocates the EIP-8148 predeploy");
    assert_eq!(native_predeploy.code, genesis.code);
    assert_eq!(native_predeploy.nonce, 1);
    assert!(native_predeploy.storage.is_empty());
}

// ==================== Predeploy: inhibitor ====================

#[test]
fn the_inhibitor_blocks_user_calls_until_the_first_system_call() {
    let mut db = hegota_db();
    assert_eq!(slot(&mut db, EXCESS_SLOT), EXCESS_INHIBITOR);
    let request = SweepRequest::new(1);

    assert!(is_revert(&user_call(&mut db, sender(0), &[], 0)));
    assert!(is_revert(&request.add(&mut db, 1)));
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());

    let report = system_call(&mut db, &[]);
    assert!(report.output.is_empty());
    assert_eq!(slot(&mut db, EXCESS_SLOT), U256::zero());

    // The same calls now succeed.
    assert_eq!(fee(&mut db), U256::from(MIN_REQUEST_FEE));
    assert!(!is_revert(&request.add(&mut db, 1)));
}

// ==================== Predeploy: fee getter ====================

#[test]
fn the_fee_getter_returns_the_minimum_fee_and_rejects_value() {
    let mut db = hegota_db();
    activate(&mut db);

    assert_eq!(fee(&mut db), U256::one());
    // Value sent to the getter is refused, to prevent loss of funds.
    assert!(is_revert(&user_call(&mut db, sender(0), &[], 1)));
}

#[test]
fn only_56_byte_calldata_adds_a_request() {
    let mut db = hegota_db();
    activate(&mut db);
    let calldata = SweepRequest::new(1).calldata();

    for length in [1, 55, 57] {
        let mut input = calldata.clone();
        input.resize(length, 0x11);
        assert!(
            is_revert(&user_call(&mut db, sender(1), &input, 1)),
            "{length}-byte calldata"
        );
    }
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());

    assert!(!is_revert(&user_call(&mut db, sender(1), &calldata, 1)));
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::one());
}

// ==================== Predeploy: add request ====================

#[test]
fn adding_a_request_queues_it_and_emits_log0() {
    let mut db = hegota_db();
    activate(&mut db);
    let request = SweepRequest::new(3);

    let report = request.add(&mut db, 1);
    assert!(matches!(report.result, TxResult::Success));

    assert_eq!(slot(&mut db, COUNT_SLOT), U256::one());
    assert_eq!(slot(&mut db, QUEUE_HEAD_SLOT), U256::zero());
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::one());
    // Queue entry 0: the source address, pubkey[0:32], then pubkey[32:48] ++
    // the big-endian threshold, left-aligned.
    let base = QUEUE_STORAGE_OFFSET;
    assert_eq!(
        slot(&mut db, base),
        U256::from_big_endian(request.source.as_bytes())
    );
    assert_eq!(
        slot(&mut db, base + 1),
        U256::from_big_endian(&request.pubkey[..32])
    );
    let mut last_word = [0u8; 32];
    last_word[..16].copy_from_slice(&request.pubkey[32..]);
    last_word[16..24].copy_from_slice(&request.threshold.to_be_bytes());
    assert_eq!(slot(&mut db, base + 2), U256::from_big_endian(&last_word));

    let logs: Vec<_> = report
        .logs
        .iter()
        .filter(|log| log.address == SWEEP)
        .collect();
    assert_eq!(logs.len(), 1, "{:?}", report.logs);
    assert!(logs[0].topics.is_empty(), "the request log is a LOG0");
    assert_eq!(logs[0].data.len(), RECORD_LENGTH);
    assert_eq!(logs[0].data.as_ref(), request.log_data().as_slice());
}

#[test]
fn a_second_request_goes_three_slots_after_the_first() {
    let mut db = hegota_db();
    activate(&mut db);
    let requests = [SweepRequest::new(1), SweepRequest::new(2)];

    enqueue(&mut db, &requests, 1);

    assert_eq!(slot(&mut db, COUNT_SLOT), U256::from(2));
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::from(2));
    assert_eq!(
        slot(&mut db, QUEUE_STORAGE_OFFSET + 3),
        U256::from_big_endian(requests[1].source.as_bytes())
    );
    assert_eq!(
        slot(&mut db, QUEUE_STORAGE_OFFSET + 4),
        U256::from_big_endian(&requests[1].pubkey[..32])
    );
}

#[test]
fn a_request_paying_less_than_the_fee_reverts() {
    let mut db = hegota_db();
    activate(&mut db);
    let request = SweepRequest::new(1);

    let report = request.add(&mut db, 0);
    assert!(is_revert(&report));
    assert!(report.logs.iter().all(|log| log.address != SWEEP));
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::zero());

    assert!(!is_revert(&request.add(&mut db, 1)));
}

// ==================== Predeploy: system call ====================

#[test]
fn the_system_call_returns_ssz_records_with_little_endian_thresholds() {
    let mut db = hegota_db();
    activate(&mut db);
    let requests = [
        SweepRequest::new(1),
        SweepRequest::new(2),
        SweepRequest::new(3),
    ];
    enqueue(&mut db, &requests, 1);

    let report = system_call(&mut db, &[]);

    let expected: Vec<u8> = requests.iter().flat_map(SweepRequest::ssz).collect();
    assert_eq!(report.output.len(), 3 * RECORD_LENGTH);
    assert_eq!(report.output.as_ref(), expected.as_slice());
    // The threshold enters big-endian and leaves little-endian.
    let threshold = &report.output[RECORD_LENGTH - 8..RECORD_LENGTH];
    assert_eq!(threshold, requests[0].threshold.to_le_bytes());
    assert_ne!(threshold, requests[0].threshold.to_be_bytes());

    // The queue drained: head and tail reset, the count resets, and the excess
    // grows by the requests above the target.
    assert_eq!(slot(&mut db, QUEUE_HEAD_SLOT), U256::zero());
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::zero());
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());
    let excess = expected_excess(U256::zero(), 3);
    assert_eq!(excess, U256::one());
    assert_eq!(slot(&mut db, EXCESS_SLOT), excess);

    // A block without requests brings the excess back down.
    let report = system_call(&mut db, &[]);
    assert!(report.output.is_empty());
    assert_eq!(slot(&mut db, EXCESS_SLOT), expected_excess(excess, 0));
    assert_eq!(slot(&mut db, EXCESS_SLOT), U256::zero());
}

#[test]
fn the_system_call_dequeues_at_most_16_requests() {
    let mut db = hegota_db();
    activate(&mut db);
    let requests: Vec<SweepRequest> = (0..18).map(SweepRequest::new).collect();
    enqueue(&mut db, &requests, 1);

    let first = system_call(&mut db, &[]);
    assert_eq!(first.output.len(), MAX_REQUESTS_PER_BLOCK * RECORD_LENGTH);
    assert_eq!(first.output.len(), 1216);
    let expected: Vec<u8> = requests[..16].iter().flat_map(SweepRequest::ssz).collect();
    assert_eq!(first.output.as_ref(), expected.as_slice());
    assert_eq!(slot(&mut db, QUEUE_HEAD_SLOT), U256::from(16));
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::from(18));
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());
    let excess = expected_excess(U256::zero(), 18);
    assert_eq!(excess, U256::from(16));
    assert_eq!(slot(&mut db, EXCESS_SLOT), excess);

    let second = system_call(&mut db, &[]);
    assert_eq!(second.output.len(), 2 * RECORD_LENGTH);
    let expected: Vec<u8> = requests[16..].iter().flat_map(SweepRequest::ssz).collect();
    assert_eq!(second.output.as_ref(), expected.as_slice());
    assert_eq!(slot(&mut db, QUEUE_HEAD_SLOT), U256::zero());
    assert_eq!(slot(&mut db, QUEUE_TAIL_SLOT), U256::zero());
    let excess = expected_excess(excess, 0);
    assert_eq!(excess, U256::from(14));
    assert_eq!(slot(&mut db, EXCESS_SLOT), excess);
}

#[test]
fn the_fee_rises_with_the_excess() {
    let mut db = hegota_db();
    activate(&mut db);
    let requests: Vec<SweepRequest> = (0..18).map(SweepRequest::new).collect();
    enqueue(&mut db, &requests, 1);
    system_call(&mut db, &[]);
    assert_eq!(slot(&mut db, EXCESS_SLOT), U256::from(16));

    let fee_at_16 = expected_fee(16);
    assert_eq!(fee_at_16, U256::from(2));
    assert_eq!(fee(&mut db), fee_at_16);

    let request = SweepRequest::new(20);
    assert!(is_revert(&request.add(&mut db, 1)));
    assert!(!is_revert(&request.add(&mut db, 2)));
}

#[test]
fn a_system_call_with_calldata_disables_the_queue_until_an_empty_one() {
    let mut db = hegota_db();
    activate(&mut db);
    let request = SweepRequest::new(1);
    enqueue(&mut db, std::slice::from_ref(&request), 1);

    // It still dequeues, but leaves the inhibitor in the excess slot.
    let report = system_call(&mut db, &[0x01]);
    assert_eq!(report.output.as_ref(), request.ssz().as_slice());
    assert_eq!(slot(&mut db, EXCESS_SLOT), EXCESS_INHIBITOR);
    assert_eq!(slot(&mut db, COUNT_SLOT), U256::zero());

    assert!(is_revert(&user_call(&mut db, sender(0), &[], 0)));
    assert!(is_revert(&request.add(&mut db, 1)));

    let report = system_call(&mut db, &[]);
    assert!(report.output.is_empty());
    assert_eq!(slot(&mut db, EXCESS_SLOT), U256::zero());
    assert_eq!(fee(&mut db), U256::one());
    assert!(!is_revert(&request.add(&mut db, 1)));
}

// ==================== Block extraction ====================

fn non_empty_encoded(requests: &[Requests]) -> Vec<EncodedRequests> {
    requests
        .iter()
        .map(Requests::encode)
        .filter(|encoded| !encoded.is_empty())
        .collect()
}

#[test]
fn a_hegota_block_appends_sweep_threshold_requests_after_the_pq_registrations() {
    let mut db = db_with(
        Some(0),
        genesis_sweep_predeploy(),
        &RETURN_AA_BYTECODE,
        &RETURN_BB_BYTECODE,
    );
    // The first Hegota block clears the inhibitor; users then queue requests.
    extract(&mut db).expect("the first Hegota block");
    let queued = [SweepRequest::new(1), SweepRequest::new(2)];
    enqueue(&mut db, &queued, 1);

    let requests = extract(&mut db).expect("ok");

    assert_eq!(requests.len(), 8);
    assert!(matches!(requests[5], Requests::ValidatorPqRegistration(_)));
    assert!(matches!(requests[6], Requests::BuilderPqRegistration(_)));
    let records: Vec<u8> = queued.iter().flat_map(SweepRequest::ssz).collect();
    match &requests[7] {
        Requests::SetSweepThreshold(data) => assert_eq!(data, &records),
        other => panic!("expected the set sweep threshold requests, got: {other:?}"),
    }

    let encoded = non_empty_encoded(&requests);
    let types: Vec<u8> = encoded.iter().map(|request| request.0[0]).collect();
    assert_eq!(types, [0x05, 0x06, 0x07]);
    let sweep_encoded = [&[0x07][..], &records].concat();
    assert_eq!(encoded[2].0.as_ref(), sweep_encoded.as_slice());

    let mut digests = Vec::new();
    for request in [&[0x05, 0xaa][..], &[0x06, 0xbb], &sweep_encoded] {
        digests.extend_from_slice(&NativeCrypto.sha256(request));
    }
    let expected_hash = H256(NativeCrypto.sha256(&digests));
    assert_eq!(compute_requests_hash(&encoded), expected_hash);
}

#[test]
fn an_empty_sweep_threshold_output_adds_nothing_to_the_requests_hash() {
    // The first Hegota block, from the genesis state: the inhibitor is still set
    // and the queue is empty.
    let mut db = hegota_db();

    let requests = extract(&mut db).expect("the first Hegota block");

    assert_eq!(requests.len(), 8);
    let encoded: Vec<EncodedRequests> = requests.iter().map(Requests::encode).collect();
    assert_eq!(encoded[7].0.as_ref(), &[0x07]);
    assert!(encoded[7].is_empty());
    assert_eq!(
        compute_requests_hash(&encoded),
        compute_requests_hash(&encoded[..7])
    );
    assert_eq!(slot(&mut db, EXCESS_SLOT), U256::zero());
}

#[test]
fn a_sweep_threshold_predeploy_without_code_invalidates_the_block() {
    let mut db = db_with(
        Some(0),
        account(&[], 1, U256::zero(), FxHashMap::default()),
        &STOP_BYTECODE,
        &STOP_BYTECODE,
    );

    match extract(&mut db) {
        Err(EvmError::SystemContractCallFailed(message)) => {
            assert!(message.contains("no code"), "got: {message}")
        }
        other => panic!("expected a failed system call, got: {other:?}"),
    }
}

#[test]
fn a_reverting_sweep_threshold_predeploy_invalidates_the_block() {
    let mut db = db_with(
        Some(0),
        account(&REVERT_BYTECODE, 1, U256::zero(), FxHashMap::default()),
        &STOP_BYTECODE,
        &STOP_BYTECODE,
    );

    match extract(&mut db) {
        Err(EvmError::SystemContractCallFailed(message)) => assert!(
            message.contains("set sweep threshold") && message.contains(&format!("{SWEEP:#x}")),
            "got: {message}"
        ),
        other => panic!("expected a failed system call, got: {other:?}"),
    }
}

#[test]
fn an_amsterdam_block_makes_no_sweep_threshold_call() {
    // Before Hegota the predeploy is not called: its empty code is no failure.
    let mut db = db_with(
        None,
        account(&[], 1, U256::zero(), FxHashMap::default()),
        &[],
        &[],
    );

    let requests = extract(&mut db).expect("ok");

    assert_eq!(requests.len(), 5);
    assert!(matches!(requests[4], Requests::BuilderExit(_)));
}

#[test]
fn the_sweep_threshold_call_comes_from_the_system_address_with_empty_calldata() {
    let mut db = db_with(
        Some(0),
        account(&CALL_PROBE_BYTECODE, 1, U256::zero(), FxHashMap::default()),
        &STOP_BYTECODE,
        &STOP_BYTECODE,
    );

    let requests = extract(&mut db).expect("ok");

    let Requests::SetSweepThreshold(output) = &requests[7] else {
        panic!("expected the set sweep threshold requests, got: {requests:?}");
    };
    assert_eq!(&output[..20], SYSTEM_ADDRESS.as_bytes());
    assert_eq!(U256::from_big_endian(&output[20..52]), U256::zero());
    let gas_left = U256::from_big_endian(&output[52..84]);
    assert!(
        gas_left > U256::from(29_000_000) && gas_left < U256::from(30_000_000),
        "a system call gets 30,000,000 gas, got {gas_left}"
    );
}

#[test]
fn sweep_threshold_requests_encode_with_type_7() {
    let encoded = Requests::SetSweepThreshold(vec![0xcc, 0xdd]).encode();

    assert_eq!(encoded.0.as_ref(), &[0x07, 0xcc, 0xdd]);
}
