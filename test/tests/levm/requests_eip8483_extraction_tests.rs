//! EIP-8483 request-extraction tests driven through `extract_all_requests_levm`.
//!
//! From Hegota, after the EIP-8282 builder exits, a block makes one system call to
//! each post-quantum registration predeploy, validators' then builders', from
//! `SYSTEM_ADDRESS` with empty calldata, and appends their outputs as requests of
//! type 0x05 and 0x06. Missing code or a failed call invalidates the block. From the
//! chain's registration cutoff the calls carry calldata, which closes the predeploys.
//!
//! The predeploys `STATICCALL` the standalone leanXMSS verifier to check a
//! registration's proof of possession. No system call reaches the verifier, so missing
//! verifier code leaves blocks valid and makes every registration revert. The tests
//! that register run the runtime code the genesis files allocate, with the proofs of
//! possession for chain id 1 of the execution-specs EIP-8483 tests.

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
use ethrex_vm::backends::levm::extract_all_requests_levm;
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
    extract_at(db, header().timestamp)
}

/// Ends a block at `timestamp`.
fn extract_at(db: &mut GeneralizedDatabase, timestamp: u64) -> Result<Vec<Requests>, EvmError> {
    let header = BlockHeader {
        timestamp,
        ..header()
    };
    extract_all_requests_levm(&[], db, &header, VMType::L1, &NativeCrypto)
}

/// `db` on a chain that closes the registration predeploys at `cutoff`.
fn with_cutoff(mut db: TestDatabase, cutoff: Option<u64>) -> GeneralizedDatabase {
    db.chain_config.pq_registration_cutoff_time = cutoff;
    GeneralizedDatabase::new(Arc::new(db))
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

/// The predeploy addresses the queues had before the EIP set their salts.
const SUPERSEDED_QUEUE_ADDRESSES: [Address; 2] = [
    H160(hex!("0000A087e18201ADFAb5f03b33Cb571F7E158344")),
    H160(hex!("00001D225E8C1148B8F9C412A514727F9808EE20")),
];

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
        salt: 20_016_546,
        constructor: &hex!("61023a80600a5f395ff3"),
        code_size: 570,
        code_hash: H256(hex!(
            "24e33823ffd7e6de6b25fcfb75d6d47636953f1ddb3a1b4cb4986cdb3589b05b"
        )),
    },
    Eip8483Contract {
        address: BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address,
        salt: 11_116_990,
        constructor: &hex!("6101f880600a5f395ff3"),
        code_size: 504,
        code_hash: H256(hex!(
            "dbdd2675b1729e4277b58dffda3a9f25bb836da5e583ab6a34f470802f2e8b26"
        )),
    },
    Eip8483Contract {
        address: LEANXMSS_VERIFIER_ADDRESS,
        salt: 5_845_599,
        constructor: &hex!("34600e5761038c8060125f395ff35b5f5ffd"),
        code_size: 908,
        code_hash: H256(hex!(
            "34334d08c800f1af261fec61ad580792487f1113de46147bb9c4587a167972ac"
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

/// `PQ_REGISTRATION_REQUEST_FEE`, charged for every request.
const REQUEST_FEE: u64 = 500_000_000_000_000;

const REQUEST_GAS_LIMIT: u64 = 10_000_000;

const SENDER: Address = H160([0x5e; 20]);

/// A leanXMSS proof of possession of `xmss_pubkey` for `bls_pubkey` on chain 1.
struct ProofOfPossession {
    bls_pubkey: Vec<u8>,
    xmss_pubkey: Vec<u8>,
    signature: Vec<u8>,
}

fn proofs_of_possession() -> Vec<ProofOfPossession> {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../fixtures/eip8483/leanxmss_pop_chain_1.json"
    ))
    .expect("parse the proof vectors");
    assert_eq!(vectors["chainId"], "0x1");
    let bytes = |proof: &serde_json::Value, field: &str| {
        let hex = proof[field].as_str().expect("a hex string");
        hex::decode(hex.trim_start_matches("0x")).expect("valid hex")
    };
    vectors["proofs"]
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
    GeneralizedDatabase::new(Arc::new(genesis_code_test_db(with_verifier)))
}

fn genesis_code_test_db(with_verifier: bool) -> TestDatabase {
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
    test_db
}

/// Sends `calldata` and the request fee from `SENDER` to `to` at Hegota on chain 1.
fn send_request(
    db: &mut GeneralizedDatabase,
    nonce: u64,
    to: Address,
    calldata: Vec<u8>,
) -> ExecutionReport {
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: POP_CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: 1,
        gas_limit: REQUEST_GAS_LIMIT,
        to: TxKind::Call(to),
        value: U256::from(REQUEST_FEE),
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
    [bls_pubkey, pq_data, &SWEEP_THRESHOLD, &proof.signature].concat()
}

/// A 2,352-byte builder registration: `builder_pubkey ++ pq_data ++ signature`.
fn builder_registration(proof: &ProofOfPossession) -> Vec<u8> {
    [&proof.bls_pubkey[..], &proof.xmss_pubkey, &proof.signature].concat()
}

/// A validator's `pq_data`: the leanXMSS public key and 40 bytes the proof does not sign.
fn validator_pq_data(proof: &ProofOfPossession) -> Vec<u8> {
    [&proof.xmss_pubkey[..], &[0xa5; 40]].concat()
}

/// A sweep threshold of 0x1234 ETH, little-endian.
const SWEEP_THRESHOLD: [u8; 2] = [0x34, 0x12];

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
        for address in SUPERSEDED_QUEUE_ADDRESSES {
            assert!(!genesis.alloc.contains_key(&address), "{address:#x}");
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
/// `source_address ++ validator_pubkey ++ pq_data ++ sweep_threshold`. The same proof
/// for another validator public key does not verify, so that registration reverts.
#[test]
fn a_validator_registration_with_a_valid_proof_is_dequeued() {
    let proofs = proofs_of_possession();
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

        let requests = extract(&mut db).expect("ok");
        let record = [
            SENDER.as_bytes(),
            &proof.bls_pubkey,
            &pq_data,
            &SWEEP_THRESHOLD,
        ]
        .concat();
        assert_eq!(record.len(), 150);
        assert_eq!(pq_registration_data(&requests), (&record[..], &[][..]));
    }
}

/// The builder predeploy accepts the same proof of possession, and the next system
/// call dequeues its 108-byte record: `source_address ++ builder_pubkey ++ pq_data`.
#[test]
fn a_builder_registration_with_a_valid_proof_is_dequeued() {
    let proof = &proofs_of_possession()[1];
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
    let proofs = proofs_of_possession();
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
        builder_registration(proof),
    );
    assert!(!builder.is_success(), "{:?}", builder.result);

    let target_pubkey = &proofs[1].bls_pubkey[..];
    let consolidation = [&proof.bls_pubkey[..], &[0; 32], target_pubkey].concat();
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

/// The calls carry no calldata before the cutoff, or ever without one, and one byte in
/// every block from it on.
#[test]
fn pq_registration_calls_carry_calldata_from_the_cutoff_on() {
    for (cutoff, timestamp, calldata_size) in [
        (None, u64::MAX, 0),
        (Some(1_000), 999, 0),
        (Some(1_000), 1_000, 1),
        (Some(1_000), u64::MAX, 1),
    ] {
        let probes = test_database(Some(0), &CALL_PROBE_BYTECODE, &CALL_PROBE_BYTECODE);
        let requests = extract_at(&mut with_cutoff(probes, cutoff), timestamp).expect("ok");
        let (validators, builders) = pq_registration_data(&requests);
        for output in [validators, builders] {
            assert_eq!(
                U256::from_big_endian(&output[20..52]),
                U256::from(calldata_size),
                "cutoff {cutoff:?}, block at {timestamp}"
            );
        }
    }
}

/// The contracts of the genesis take registrations up to and including the first block
/// at or after the cutoff, whose own are still dequeued. From the next block on every
/// registration reverts, and later blocks keep the contracts closed.
#[test]
fn the_genesis_contracts_refuse_registrations_after_the_cutoff_block() {
    const CUTOFF: u64 = 1_000;
    let proofs = proofs_of_possession();
    let validator = VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let builder = BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let consolidation = [
        &proofs[0].bls_pubkey[..],
        &[0; 32],
        &proofs[1].bls_pubkey[..],
    ]
    .concat();
    // One request of each kind.
    let requests = [
        (
            validator,
            validator_registration(
                &proofs[0].bls_pubkey,
                &validator_pq_data(&proofs[0]),
                &proofs[0],
            ),
        ),
        (validator, consolidation),
        (builder, builder_registration(&proofs[1])),
    ];
    let mut nonce = 0;
    let mut send_all = |db: &mut GeneralizedDatabase| -> Vec<bool> {
        requests
            .iter()
            .map(|(to, calldata)| {
                let report = send_request(db, nonce, *to, calldata.clone());
                nonce += 1;
                report.is_success()
            })
            .collect()
    };

    let mut db = with_cutoff(genesis_code_test_db(true), Some(CUTOFF));
    // The block before the cutoff, then the one that closes the contracts.
    for timestamp in [CUTOFF - 12, CUTOFF] {
        assert_eq!(send_all(&mut db), [true; 3], "block at {timestamp}");
        let requests = extract_at(&mut db, timestamp).expect("ok");
        let (validators, builders) = pq_registration_data(&requests);
        assert_eq!((validators.len(), builders.len()), (2 * 150, 108));
    }
    for timestamp in [CUTOFF + 12, CUTOFF + 24] {
        assert_eq!(send_all(&mut db), [false; 3], "block at {timestamp}");
        let requests = extract_at(&mut db, timestamp).expect("ok");
        assert_eq!(pq_registration_data(&requests), (&[][..], &[][..]));
    }
}

/// Closing a contract does not drop what it already queued: a queue longer than one
/// block dequeues keeps draining in the blocks after the cutoff.
#[test]
fn a_closed_contract_still_drains_its_queue() {
    const CUTOFF: u64 = 1_000;
    const QUEUE_TAIL_SLOT: u64 = 3;
    let address = VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS.address;
    let mut queue = predeploy(&genesis_code(address));
    // 1,024 requests, one block's worth, and one more. Their records read as zeroes.
    queue
        .storage
        .insert(H256::from_low_u64_be(QUEUE_TAIL_SLOT), U256::from(1_025));
    let mut db = with_cutoff(
        genesis_code_test_db(true).with_account(address, queue),
        Some(CUTOFF),
    );

    for (timestamp, dequeued) in [(CUTOFF, 1_024), (CUTOFF + 12, 1), (CUTOFF + 24, 0)] {
        let requests = extract_at(&mut db, timestamp).expect("ok");
        let (validators, _) = pq_registration_data(&requests);
        assert_eq!(validators.len(), dequeued * 150, "block at {timestamp}");
    }
}
