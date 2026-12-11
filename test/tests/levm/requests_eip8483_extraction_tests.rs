//! EIP-8483 request-extraction tests driven through `extract_all_requests_levm`.
//!
//! From Hegota, after the EIP-8282 builder exits, a block makes one system call to
//! each post-quantum registration predeploy, validators' then builders', from
//! `SYSTEM_ADDRESS` with empty calldata, and appends their outputs as requests of
//! type 0x05 and 0x06. Missing code or a failed call invalidates the block.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, NativeCrypto, U256,
    constants::{EMPTY_TRIE_HASH, SYSTEM_ADDRESS},
    types::{
        Account, AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, requests::Requests,
    },
};
use ethrex_levm::{
    db::{Database, gen_db::GeneralizedDatabase},
    errors::DatabaseError,
    vm::VMType,
};
use ethrex_vm::EvmError;
use ethrex_vm::backends::levm::extract_all_requests_levm;
use ethrex_vm::system_contracts::{
    BUILDER_DEPOSIT_CONTRACT_ADDRESS, BUILDER_EXIT_CONTRACT_ADDRESS,
    BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS,
    VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
};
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
        prague_time: Some(0),
        amsterdam_time: Some(0),
        hegota_time,
        ..Default::default()
    }
}

/// Every request predeploy with `code`, the two EIP-8483 ones with
/// `validator_code` and `builder_code`.
fn db(hegota_time: Option<u64>, validator_code: &[u8], builder_code: &[u8]) -> GeneralizedDatabase {
    let stop = &STOP_BYTECODE[..];
    let test_db = TestDatabase::new(chain_config(hegota_time))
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
        .with_account(
            SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS.address,
            predeploy(stop),
        );
    GeneralizedDatabase::new(Arc::new(test_db))
}

fn extract(db: &mut GeneralizedDatabase) -> Result<Vec<Requests>, EvmError> {
    extract_all_requests_levm(&[], db, &header(), VMType::L1, &NativeCrypto)
}

// ==================== Tests ====================

#[test]
fn hegota_appends_pq_registration_requests_after_builder_exits() {
    let requests = extract(&mut db(Some(0), &STOP_BYTECODE, &STOP_BYTECODE)).expect("ok");

    assert_eq!(requests.len(), 8);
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

    for request in &requests[5..7] {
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
