//! EIP-8483 request-extraction tests driven through `extract_all_requests_levm`.
//!
//! From Hegota, after the EIP-8282 builder exits, a block makes one system call to
//! each post-quantum registration predeploy, validators' then builders', from
//! `SYSTEM_ADDRESS` with empty calldata, and appends their outputs as requests of
//! type 0x05 and 0x06. Missing code or a failed call invalidates the block.
//!
//! The predeploys `STATICCALL` the standalone leanXMSS verifier to check a
//! registration's proof of possession. No system call reaches the verifier, so missing
//! verifier code leaves blocks valid and makes every registration revert. The tests
//! that register run the runtime code the genesis files allocate, with the proofs of
//! possession for chain id 1 of the execution-specs EIP-8483 tests. A proof names the
//! role it is for, so there is one list for validators and one for builders.

use bytes::Bytes;
use ethrex_common::{
    Address, H160, H256, NativeCrypto, U256,
    constants::{EMPTY_TRIE_HASH, SYSTEM_ADDRESS},
    types::{
        Account, AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, EIP1559Transaction,
        Fork, Genesis, Transaction, TxKind, requests::Requests,
    },
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_levm::{
    db::{Database, gen_db::GeneralizedDatabase},
    environment::{EVMConfig, Environment},
    errors::{DatabaseError, ExecutionReport},
    tracing::LevmCallTracer,
    utils::calculate_create2_address,
    vm::{VM, VMType},
};
use ethrex_vm::EvmError;
use ethrex_vm::backends::levm::{extract_all_requests_levm, generic_system_contract_levm};
use ethrex_vm::system_contracts::{
    BUILDER_DEPOSIT_CONTRACT_ADDRESS, BUILDER_EXIT_CONTRACT_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    LEANXMSS_VERIFIER_ADDRESS, VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS,
    WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
};
use hex_literal::hex;
use rustc_hash::FxHashMap;
use std::sync::Arc;

// ==================== Test Database ====================

/// In-memory DB for the extraction tests. Unlike the shared `test_db`, this one
/// carries a configurable `ChainConfig` so the Hegota fork gate can be toggled.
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

/// Halts successfully with empty output.
const STOP_BYTECODE: [u8; 1] = [0x00];

/// PUSH0 PUSH0 REVERT.
const REVERT_BYTECODE: [u8; 3] = [0x5f, 0x5f, 0xfd];

/// Returns what the system call looks like from inside: the caller (20 bytes),
/// the calldata size (32 bytes) and the gas left (32 bytes).
const CALL_PROBE_BYTECODE: [u8; 16] = [
    0x33, 0x5f, 0x52, // MSTORE(0, CALLER)
    0x36, 0x60, 0x20, 0x52, // MSTORE(32, CALLDATASIZE)
    0x5a, 0x60, 0x40, 0x52, // MSTORE(64, GAS)
    0x60, 0x54, 0x60, 0x0c, 0xf3, // RETURN(12, 84)
];

fn predeploy(code: &[u8]) -> Account {
    Account::new(
        U256::zero(),
        Code::from_bytecode(Bytes::copy_from_slice(code), &NativeCrypto),
        1,
        FxHashMap::default(),
    )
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
        chain_id: POP_CHAIN_ID,
        prague_time: Some(0),
        amsterdam_time: Some(0),
        hegota_time,
        ..Default::default()
    }
}

/// Every request predeploy with `code`, the two EIP-8483 ones with
/// `validator_code` and `builder_code`.
fn db(hegota_time: Option<u64>, validator_code: &[u8], builder_code: &[u8]) -> GeneralizedDatabase {
    GeneralizedDatabase::new(Arc::new(test_database(
        hegota_time,
        validator_code,
        builder_code,
    )))
}

fn test_database(
    hegota_time: Option<u64>,
    validator_code: &[u8],
    builder_code: &[u8],
) -> TestDatabase {
    let stop = &STOP_BYTECODE[..];
    TestDatabase::new(chain_config(hegota_time))
        .with_account(
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(stop),
        )
        .with_account(
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(stop),
        )
        .with_account(BUILDER_DEPOSIT_CONTRACT_ADDRESS.address, predeploy(stop))
        .with_account(BUILDER_EXIT_CONTRACT_ADDRESS.address, predeploy(stop))
        .with_account(
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(validator_code),
        )
        .with_account(
            BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(builder_code),
        )
}

fn extract(db: &mut GeneralizedDatabase) -> Result<Vec<Requests>, EvmError> {
    extract_all_requests_levm(&[], db, &header(), VMType::L1, &NativeCrypto)
}

/// The outputs of the validator and the builder registration system calls.
fn pq_registration_data(requests: &[Requests]) -> (&[u8], &[u8]) {
    match requests {
        [
            ..,
            Requests::ValidatorPqRegistration(validators),
            Requests::BuilderPqRegistration(builders),
        ] => (validators, builders),
        _ => panic!("expected the post-quantum registration requests last, got: {requests:?}"),
    }
}

// ==================== EIP-8483 contracts ====================

const HEGOTA_GENESIS: &str = include_str!("../../../fixtures/genesis/l1-hegota.json");
const NATIVE_GENESIS: &str = include_str!("../../../fixtures/genesis/l1_native.json");

/// The EIP-7997 `CREATE2` factory.
const CREATE2_FACTORY: Address = H160(hex!("4e59b44847b379578588920cA78FbF26c0B4956C"));

/// One of the three contracts of EIP-8483, as the EIP specifies it: the init code is
/// `constructor` followed by the runtime code, deployed by the EIP-7997 factory with
/// `salt`.
struct Eip8483Contract {
    address: Address,
    salt: u64,
    constructor: &'static [u8],
    code_size: usize,
    code_hash: H256,
}

const EIP8483_CONTRACTS: [Eip8483Contract; 3] = [
    Eip8483Contract {
        address: VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        salt: 79_058_036,
        constructor: &hex!("34600e576102238060125f395ff35b5f5ffd"),
        code_size: 547,
        code_hash: H256(hex!(
            "41b415a30bf54531b9d83eff972e923f1f0ac593f7ea68250da2c995b6941726"
        )),
    },
    Eip8483Contract {
        address: BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        salt: 58_387_999,
        constructor: &hex!("34600e576101dd8060125f395ff35b5f5ffd"),
        code_size: 477,
        code_hash: H256(hex!(
            "8a2a466e7a51832a35ff7ed014845711047012400e3dab65878727e945eb3ce6"
        )),
    },
    Eip8483Contract {
        address: LEANXMSS_VERIFIER_ADDRESS,
        salt: 8_465_200,
        constructor: &hex!("34600e5761030c8060125f395ff35b5f5ffd"),
        code_size: 780,
        code_hash: H256(hex!(
            "d3ac6a26159bcd73f8cca31bc226f7d03d16c3ade23630c7f7f2073e1a85a560"
        )),
    },
];

/// The runtime code the Hegota genesis allocates at `address`.
fn genesis_code(address: Address) -> Vec<u8> {
    let genesis: Genesis = serde_json::from_str(HEGOTA_GENESIS).expect("parse the genesis");
    genesis
        .alloc
        .get(&address)
        .unwrap_or_else(|| panic!("{address:#x} is allocated"))
        .code
        .to_vec()
}

// ==================== Registrations ====================

/// The chain id the proofs of possession sign.
const POP_CHAIN_ID: u64 = 1;

const REQUEST_GAS_LIMIT: u64 = 10_000_000;

const SENDER: Address = H160([0x5e; 20]);

/// A leanXMSS proof of possession of `xmss_pubkey` for `bls_pubkey`, one role and chain 1.
struct ProofOfPossession {
    bls_pubkey: Vec<u8>,
    xmss_pubkey: Vec<u8>,
    signature: Vec<u8>,
}

fn validator_proofs() -> Vec<ProofOfPossession> {
    proofs_of_possession("validatorProofs")
}

fn builder_proofs() -> Vec<ProofOfPossession> {
    proofs_of_possession("builderProofs")
}

fn proofs_of_possession(role: &str) -> Vec<ProofOfPossession> {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../fixtures/eip8483/leanxmss_pop_chain_1.json"
    ))
    .expect("parse the proof vectors");
    assert_eq!(vectors["chainId"], "0x1");
    let bytes = |proof: &serde_json::Value, field: &str| {
        let hex = proof[field].as_str().expect("a hex string");
        hex::decode(hex.trim_start_matches("0x")).expect("valid hex")
    };
    vectors[role]
        .as_array()
        .expect("a list of proofs")
        .iter()
        .map(|proof| ProofOfPossession {
            bls_pubkey: bytes(proof, "blsPubkey"),
            xmss_pubkey: bytes(proof, "xmssPubkey"),
            signature: bytes(proof, "signature"),
        })
        .collect()
}

/// The request predeploys of `db` with the code the Hegota genesis allocates for the
/// EIP-8483 ones, the leanXMSS verifier if `with_verifier`, and a funded `SENDER`.
fn genesis_code_db(with_verifier: bool) -> GeneralizedDatabase {
    let mut test_db = test_database(
        Some(0),
        &genesis_code(VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address),
        &genesis_code(BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address),
    )
    .with_account(
        SENDER,
        Account::new(
            U256::from(10).pow(U256::from(18)),
            Code::from_bytecode(Bytes::new(), &NativeCrypto),
            0,
            FxHashMap::default(),
        ),
    );
    if with_verifier {
        test_db = test_db.with_account(
            LEANXMSS_VERIFIER_ADDRESS,
            predeploy(&genesis_code(LEANXMSS_VERIFIER_ADDRESS)),
        );
    }
    GeneralizedDatabase::new(Arc::new(test_db))
}

/// Sends `calldata` from `SENDER` to `to`, without value, at Hegota on chain 1.
fn send_request(
    db: &mut GeneralizedDatabase,
    nonce: u64,
    to: Address,
    calldata: Vec<u8>,
) -> ExecutionReport {
    send_request_with_value(db, nonce, to, calldata, 0)
}

fn send_request_with_value(
    db: &mut GeneralizedDatabase,
    nonce: u64,
    to: Address,
    calldata: Vec<u8>,
    value: u64,
) -> ExecutionReport {
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: POP_CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: U256::zero(),
        max_fee_per_gas: U256::one(),
        gas_limit: REQUEST_GAS_LIMIT,
        to: TxKind::Call(to),
        value: U256::from(value),
        data: Bytes::from(calldata),
        ..Default::default()
    });
    let env = Environment {
        origin: SENDER,
        gas_limit: REQUEST_GAS_LIMIT,
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        chain_id: U256::from(POP_CHAIN_ID),
        base_fee_per_gas: U256::from(1),
        gas_price: U256::from(1),
        tx_max_fee_per_gas: Some(U256::from(1)),
        tx_nonce: nonce,
        block_gas_limit: header().gas_limit,
        ..Default::default()
    };
    let mut vm = VM::new(
        env,
        db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("VM::new");
    vm.execute().expect("the transaction is valid")
}

/// A 2,394-byte validator registration: `validator_pubkey ++ pq_data ++
/// sweep_threshold ++ signature`.
fn validator_registration(bls_pubkey: &[u8], pq_data: &[u8], proof: &ProofOfPossession) -> Vec<u8> {
    [
        bls_pubkey,
        pq_data,
        &SWEEP_THRESHOLD.to_be_bytes(),
        &proof.signature,
    ]
    .concat()
}

/// A 2,352-byte builder registration: `builder_pubkey ++ pq_data ++ signature`.
fn builder_registration(proof: &ProofOfPossession) -> Vec<u8> {
    [&proof.bls_pubkey[..], &proof.xmss_pubkey, &proof.signature].concat()
}

/// A validator's `pq_data`: the leanXMSS public key and 40 bytes the proof does not sign.
fn validator_pq_data(proof: &ProofOfPossession) -> Vec<u8> {
    [&proof.xmss_pubkey[..], &[0xa5; 40]].concat()
}

/// A 128-byte consolidation: `validator_pubkey ++ 0x00 * 32 ++ target_pubkey`.
fn validator_consolidation(bls_pubkey: &[u8], target_pubkey: &[u8]) -> Vec<u8> {
    [bls_pubkey, &[0; 32], target_pubkey].concat()
}

/// A sweep threshold in ETH. Calldata and the log hold it big-endian, and the dequeued
/// record little-endian, so its two bytes differ.
const SWEEP_THRESHOLD: u16 = 0x1234;

/// The storage slots of both predeploys that hold the inhibitor and the queue's bounds.
const INHIBITOR_SLOT: u64 = 0;
const QUEUE_HEAD_SLOT: u64 = 2;
const QUEUE_TAIL_SLOT: u64 = 3;

fn storage_at(db: &GeneralizedDatabase, address: Address, slot: u64) -> U256 {
    let key = H256::from_low_u64_be(slot);
    let cached = db
        .current_accounts_state
        .get(&address)
        .and_then(|account| account.storage.get(&key).copied());
    cached.unwrap_or_else(|| {
        db.store
            .get_storage_value(address, key)
            .expect("read a storage slot")
    })
}

// ==================== Tests ====================

#[test]
fn hegota_appends_pq_registration_requests_after_builder_exits() {
    let requests = extract(&mut db(Some(0), &STOP_BYTECODE, &STOP_BYTECODE)).expect("ok");

    assert_eq!(requests.len(), 7);
    assert!(matches!(requests[4], Requests::BuilderExit(_)));
    assert!(matches!(requests[5], Requests::ValidatorPqRegistration(_)));
    assert!(matches!(requests[6], Requests::BuilderPqRegistration(_)));
}

#[test]
fn amsterdam_makes_no_pq_registration_calls() {
    // Before Hegota the predeploys are not called: their empty code is no failure.
    let requests = extract(&mut db(None, &[], &[])).expect("ok");

    assert_eq!(requests.len(), 5);
    assert!(matches!(requests[4], Requests::BuilderExit(_)));
}

#[test]
fn a_pq_registration_predeploy_without_code_invalidates_the_block() {
    for (validator_code, builder_code) in [(&[][..], &STOP_BYTECODE[..]), (&STOP_BYTECODE, &[])] {
        let result = extract(&mut db(Some(0), validator_code, builder_code));
        assert!(
            matches!(result, Err(EvmError::SystemContractCallFailed(_))),
            "got: {result:?}"
        );
    }
}

#[test]
fn a_reverting_pq_registration_predeploy_invalidates_the_block() {
    for (validator_code, builder_code, address) in [
        (
            &REVERT_BYTECODE[..],
            &STOP_BYTECODE[..],
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        ),
        (
            &STOP_BYTECODE,
            &REVERT_BYTECODE,
            BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        ),
    ] {
        match extract(&mut db(Some(0), validator_code, builder_code)) {
            Err(EvmError::SystemContractCallFailed(message)) => assert!(
                message.contains("post-quantum registration")
                    && message.contains(&format!("{address:#x}")),
                "got: {message}"
            ),
            other => panic!("expected a failed system call, got: {other:?}"),
        }
    }
}

#[test]
fn pq_registration_calls_come_from_the_system_address_with_empty_calldata() {
    let requests =
        extract(&mut db(Some(0), &CALL_PROBE_BYTECODE, &CALL_PROBE_BYTECODE)).expect("ok");

    for request in &requests[5..] {
        let (Requests::ValidatorPqRegistration(output) | Requests::BuilderPqRegistration(output)) =
            request
        else {
            panic!("expected a post-quantum registration request, got: {request:?}");
        };
        assert_eq!(&output[..20], SYSTEM_ADDRESS.as_bytes());
        assert_eq!(U256::from_big_endian(&output[20..52]), U256::zero());
        let gas_left = U256::from_big_endian(&output[52..84]);
        assert!(
            gas_left > U256::from(29_000_000) && gas_left < U256::from(30_000_000),
            "a system call gets 30,000,000 gas, got {gas_left}"
        );
    }
}

#[test]
fn pq_registration_requests_encode_with_types_5_and_6() {
    let validator = Requests::ValidatorPqRegistration(vec![0xaa]).encode();
    let builder = Requests::BuilderPqRegistration(vec![0xbb]).encode();

    assert_eq!(validator.0.as_ref(), &[0x05, 0xaa]);
    assert_eq!(builder.0.as_ref(), &[0x06, 0xbb]);
}

/// Both genesis files allocate the three EIP-8483 contracts with the runtime code the
/// EIP specifies, at the addresses the EIP-7997 factory deploys that code to with the
/// EIP's salts, with nonce 1, no balance and empty storage.
#[test]
fn genesis_allocates_the_eip8483_contracts_at_their_create2_addresses() {
    for file in [HEGOTA_GENESIS, NATIVE_GENESIS] {
        let genesis: Genesis = serde_json::from_str(file).expect("parse the genesis");
        // Every version of the contracts has an address ending in 0x8483: none but the
        // current one is allocated.
        let allocated = genesis
            .alloc
            .keys()
            .filter(|address| address.as_bytes().ends_with(&hex!("8483")));
        assert_eq!(allocated.count(), EIP8483_CONTRACTS.len());
        for contract in &EIP8483_CONTRACTS {
            let address = contract.address;
            let account = genesis
                .alloc
                .get(&address)
                .unwrap_or_else(|| panic!("{address:#x} is allocated"));
            assert_eq!(account.code.len(), contract.code_size, "{address:#x}");
            assert_eq!(
                H256(keccak_hash(&account.code)),
                contract.code_hash,
                "{address:#x}"
            );
            assert_eq!(account.nonce, 1, "{address:#x}");
            assert!(account.balance.is_zero(), "{address:#x}");
            assert!(account.storage.is_empty(), "{address:#x}");
            let init_code = [contract.constructor, &account.code].concat();
            let create2_address =
                calculate_create2_address(CREATE2_FACTORY, &init_code, U256::from(contract.salt))
                    .expect("a CREATE2 address");
            assert_eq!(create2_address, address);
        }
    }
}

/// No system call reaches the leanXMSS verifier, so a Hegota block without its code is
/// valid, while one without the code of either queue is not.
#[test]
fn missing_verifier_code_leaves_a_hegota_block_valid_but_missing_queue_code_does_not() {
    let validator_code = genesis_code(VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address);
    let builder_code = genesis_code(BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address);

    let requests = extract(&mut db(Some(0), &validator_code, &builder_code)).expect("ok");
    assert_eq!(pq_registration_data(&requests), (&[][..], &[][..]));

    for (validator_code, builder_code) in
        [(&[][..], &builder_code[..]), (&validator_code[..], &[][..])]
    {
        let result = extract(&mut db(Some(0), validator_code, builder_code));
        assert!(
            matches!(result, Err(EvmError::SystemContractCallFailed(_))),
            "got: {result:?}"
        );
    }
}

/// A validator registration whose proof of possession verifies is queued, at leaf 0 and
/// at the last leaf, and the next system call dequeues its 150-byte record:
/// `source_address ++ validator_pubkey ++ pq_data ++ sweep_threshold`. The registration
/// logs the same record, except that the sweep threshold is big-endian in the log, as in
/// calldata, and little-endian in what the system call returns. The same proof for another
/// validator public key does not verify, so that registration reverts.
#[test]
fn a_validator_registration_with_a_valid_proof_is_dequeued() {
    let proofs = validator_proofs();
    for (proof, other) in [(&proofs[0], &proofs[1]), (&proofs[2], &proofs[3])] {
        let mut db = genesis_code_db(true);
        let pq_data = validator_pq_data(proof);
        let wrong_key = validator_registration(&other.bls_pubkey, &pq_data, proof);
        let report = send_request(
            &mut db,
            0,
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            wrong_key,
        );
        assert!(!report.is_success(), "{:?}", report.result);

        let registration = validator_registration(&proof.bls_pubkey, &pq_data, proof);
        assert_eq!(registration.len(), 2394);
        let report = send_request(
            &mut db,
            1,
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            registration,
        );
        assert!(report.is_success(), "{:?}", report.result);

        let record = |sweep_threshold: [u8; 2]| {
            [
                SENDER.as_bytes(),
                &proof.bls_pubkey,
                &pq_data,
                &sweep_threshold,
            ]
            .concat()
        };
        assert_eq!(report.logs.len(), 1);
        assert!(report.logs[0].topics.is_empty());
        assert_eq!(report.logs[0].data, record([0x12, 0x34]));

        let requests = extract(&mut db).expect("ok");
        let dequeued = record([0x34, 0x12]);
        assert_eq!(dequeued.len(), 150);
        assert_eq!(pq_registration_data(&requests), (&dequeued[..], &[][..]));
    }
}

/// A builder registration whose proof of possession verifies is queued, and the next system
/// call dequeues its 108-byte record: `source_address ++ builder_pubkey ++ pq_data`.
#[test]
fn a_builder_registration_with_a_valid_proof_is_dequeued() {
    let proof = &builder_proofs()[1];
    let mut db = genesis_code_db(true);
    let registration = builder_registration(proof);
    assert_eq!(registration.len(), 2352);
    let report = send_request(
        &mut db,
        0,
        BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        registration,
    );
    assert!(report.is_success(), "{:?}", report.result);

    let requests = extract(&mut db).expect("ok");
    let record = [SENDER.as_bytes(), &proof.bls_pubkey, &proof.xmss_pubkey].concat();
    assert_eq!(record.len(), 108);
    assert_eq!(pq_registration_data(&requests), (&[][..], &record[..]));
}

/// Without the leanXMSS verifier, validator and builder registrations revert even with
/// a valid proof, while a 128-byte consolidation, which needs no proof, is queued and
/// dequeued as `source_address ++ validator_pubkey ++ 0x00 * 32 ++ target_pubkey`
/// with a zero sweep threshold.
#[test]
fn without_the_verifier_registrations_revert_and_consolidations_are_dequeued() {
    let proofs = validator_proofs();
    let proof = &proofs[0];
    let mut db = genesis_code_db(false);
    let validator = send_request(
        &mut db,
        0,
        VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        validator_registration(&proof.bls_pubkey, &validator_pq_data(proof), proof),
    );
    assert!(!validator.is_success(), "{:?}", validator.result);
    let builder = send_request(
        &mut db,
        1,
        BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        builder_registration(&builder_proofs()[0]),
    );
    assert!(!builder.is_success(), "{:?}", builder.result);

    let target_pubkey = &proofs[1].bls_pubkey[..];
    let consolidation = validator_consolidation(&proof.bls_pubkey, target_pubkey);
    assert_eq!(consolidation.len(), 128);
    let report = send_request(
        &mut db,
        2,
        VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        consolidation,
    );
    assert!(report.is_success(), "{:?}", report.result);

    let requests = extract(&mut db).expect("ok");
    let record = [
        SENDER.as_bytes(),
        &proof.bls_pubkey,
        &[0; 32],
        target_pubkey,
        &[0; 2],
    ]
    .concat();
    assert_eq!(record.len(), 150);
    assert_eq!(pq_registration_data(&requests), (&record[..], &[][..]));
}

/// A proof of possession signs the role it is for: each predeploy rejects, for the same
/// keys, the proof the other one accepts.
#[test]
fn a_proof_of_possession_for_the_other_role_is_rejected() {
    let validator_predeploy = VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let builder_predeploy = BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let as_validator = |proof: &ProofOfPossession| {
        validator_registration(&proof.bls_pubkey, &validator_pq_data(proof), proof)
    };
    let (validator_proof, builder_proof) = (&validator_proofs()[0], &builder_proofs()[0]);

    let mut db = genesis_code_db(true);
    for (nonce, (predeploy, registration, accepted)) in [
        (validator_predeploy, as_validator(builder_proof), false),
        (
            builder_predeploy,
            builder_registration(validator_proof),
            false,
        ),
        (validator_predeploy, as_validator(validator_proof), true),
        (builder_predeploy, builder_registration(builder_proof), true),
    ]
    .into_iter()
    .enumerate()
    {
        let report = send_request(&mut db, nonce as u64, predeploy, registration);
        assert_eq!(report.is_success(), accepted, "request {nonce}");
    }
}

/// The predeploys charge no fee and take no value: a request they accept without value
/// reverts with one wei. There is no fee to read either, so empty calldata reverts.
#[test]
fn a_request_with_value_or_without_calldata_reverts() {
    let validator_predeploy = VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let builder_predeploy = BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let proofs = validator_proofs();
    let proof = &proofs[0];

    for (predeploy, request) in [
        (
            validator_predeploy,
            validator_registration(&proof.bls_pubkey, &validator_pq_data(proof), proof),
        ),
        (
            validator_predeploy,
            validator_consolidation(&proof.bls_pubkey, &proofs[1].bls_pubkey),
        ),
        (
            builder_predeploy,
            builder_registration(&builder_proofs()[0]),
        ),
    ] {
        let mut db = genesis_code_db(true);
        let with_value = send_request_with_value(&mut db, 0, predeploy, request.clone(), 1);
        assert!(!with_value.is_success(), "{} bytes", request.len());
        let empty = send_request(&mut db, 1, predeploy, Vec::new());
        assert!(!empty.is_success(), "{predeploy:#x}");
        assert!(empty.output.is_empty());
        let report = send_request(&mut db, 2, predeploy, request);
        assert!(report.is_success(), "{:?}", report.result);
    }
}

/// A system call with calldata disables the queue and does nothing else: it returns no
/// request and leaves the queue as it is, and requests revert from then on. The next one
/// without calldata, which is the one a block makes, dequeues what was queued and enables
/// the queue again.
#[test]
fn a_system_call_with_calldata_disables_the_queue_without_dequeuing() {
    let validators = validator_proofs();
    let builders = builder_proofs();
    let mut db = genesis_code_db(true);
    let mut nonce = 0;
    let mut send = |db: &mut GeneralizedDatabase, predeploy, request| {
        let report = send_request(db, nonce, predeploy, request);
        nonce += 1;
        report.is_success()
    };
    let consolidation = |validator: usize, target: usize| {
        validator_consolidation(
            &validators[validator].bls_pubkey,
            &validators[target].bls_pubkey,
        )
    };
    let queues = [
        (
            VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            consolidation(0, 1),
            consolidation(2, 3),
        ),
        (
            BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
            builder_registration(&builders[0]),
            builder_registration(&builders[1]),
        ),
    ];

    for (predeploy, queued, rejected) in &queues {
        assert!(send(&mut db, *predeploy, queued.clone()));
        let report = generic_system_contract_levm(
            &header(),
            Bytes::from_static(&[0x00]),
            &mut db,
            *predeploy,
            SYSTEM_ADDRESS,
            VMType::L1,
            &NativeCrypto,
        )
        .expect("the system call runs");
        assert!(report.is_success(), "{:?}", report.result);
        assert!(report.output.is_empty());
        assert_eq!(storage_at(&db, *predeploy, INHIBITOR_SLOT), U256::MAX);
        assert_eq!(storage_at(&db, *predeploy, QUEUE_HEAD_SLOT), U256::zero());
        assert_eq!(storage_at(&db, *predeploy, QUEUE_TAIL_SLOT), U256::one());
        assert!(!send(&mut db, *predeploy, rejected.clone()));
    }

    let consolidation_record = [
        SENDER.as_bytes(),
        &validators[0].bls_pubkey,
        &[0; 32],
        &validators[1].bls_pubkey,
        &[0; 2],
    ]
    .concat();
    let builder_record = [
        SENDER.as_bytes(),
        &builders[0].bls_pubkey,
        &builders[0].xmss_pubkey,
    ]
    .concat();
    let requests = extract(&mut db).expect("ok");
    assert_eq!(
        pq_registration_data(&requests),
        (&consolidation_record[..], &builder_record[..])
    );

    for (predeploy, _, accepted) in queues {
        assert_eq!(storage_at(&db, predeploy, INHIBITOR_SLOT), U256::zero());
        assert!(send(&mut db, predeploy, accepted));
    }
}
