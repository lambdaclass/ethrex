//! eth_call / eth_estimateGas environment construction.
//!
//! Simulation must never be stricter than execution: it predicts what
//! execution does, so a header the executor would run with `SLOTNUM` reading
//! zero must not make `eth_call` fail. The simulation env builder used to
//! reject a header whose `slot_number` was `None` under Amsterdam+ rules while
//! the execution env builder defaulted it to zero; these tests pin the two to
//! the same behavior.
//!
//! A canonical Amsterdam header always carries a slot — header validation
//! rejects one that doesn't, the genesis builder fills in `Some(0)`, and
//! `engine_newPayloadV5` requires the field — so the divergence is not
//! reachable through normal block import. It is reachable when a devnet's fork
//! timestamps are moved so that Amsterdam retroactively covers headers already
//! stored under earlier rules.

use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    AccessListEntry, Account, BlockHeader, ChainConfig, Code, GenericTransaction, TxKind,
};
use ethrex_common::{Address, H256, U256, constants::EMPTY_TRIE_HASH};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::errors::TxValidationError;
use ethrex_levm::vm::VMType;
use ethrex_storage::{EngineType, Store};
use ethrex_vm::backends::ExecutionGasCap;
use ethrex_vm::backends::levm::{LEVM, calculate_gas_price_for_generic};
use ethrex_vm::{DynVmDatabase, EvmError, ExecutionResult, VMError};
use rustc_hash::FxHashMap;
use std::sync::Arc;

const SENDER: Address = Address::repeat_byte(0xAA);
/// Holds `SLOTNUM_READER_CODE`, so calling it returns the slot the environment
/// was built with. Asserting on that value is what distinguishes a slot that
/// actually reached the environment from one that was silently dropped.
const SLOTNUM_READER: Address = Address::repeat_byte(0xBB);

/// Holds `GASLIMIT_READER_CODE`, so calling it returns the block gas limit the
/// environment was built with.
const GASLIMIT_READER: Address = Address::repeat_byte(0xCC);

/// `SLOTNUM; PUSH0; MSTORE; PUSH1 0x20; PUSH0; RETURN` — returns the slot
/// number as a 32-byte word.
const SLOTNUM_READER_CODE: [u8; 7] = [0x4B, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];

/// `GASLIMIT; PUSH1 0x00; MSTORE; PUSH1 0x20; PUSH1 0x00; RETURN` — returns the
/// block gas limit as a 32-byte word. Byte-for-byte the probe used to report the
/// divergence against the other five clients (`0x4560005260206000f3`).
const GASLIMIT_READER_CODE: [u8; 9] = [0x45, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3];

/// Holds `BLOBBASEFEE_READER_CODE`, so calling it returns the blob base fee the
/// environment was built with.
const BLOBBASEFEE_READER: Address = Address::repeat_byte(0xDD);

/// `BLOBBASEFEE; PUSH0; MSTORE; PUSH1 0x20; PUSH0; RETURN` — returns the blob base
/// fee as a 32-byte word.
const BLOBBASEFEE_READER_CODE: [u8; 7] = [0x4A, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];

/// The header gas limit every test in this file builds its block with.
const BLOCK_GAS_LIMIT: u64 = 30_000_000;

fn amsterdam_db_and_header(slot_number: Option<u64>) -> (GeneralizedDatabase, BlockHeader) {
    // Activate everything up to Amsterdam from genesis.
    let chain_config = ChainConfig {
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        amsterdam_time: Some(0),
        ..Default::default()
    };
    db_and_header(chain_config, slot_number)
}

fn db_and_header(
    chain_config: ChainConfig,
    slot_number: Option<u64>,
) -> (GeneralizedDatabase, BlockHeader) {
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    // Set the config on the SAME store the VM reads (the field is a per-Store
    // in-memory copy, so setting it on a clone would not propagate).
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        store.set_chain_config(&chain_config).await.unwrap();
    });

    let header = BlockHeader {
        number: 1,
        timestamp: 1,
        gas_limit: BLOCK_GAS_LIMIT,
        base_fee_per_gas: Some(7),
        state_root: *EMPTY_TRIE_HASH,
        slot_number,
        ..Default::default()
    };

    let vm_db: DynVmDatabase = Box::new(StoreVmDatabase::new(store, header.clone()).unwrap());
    let mut cache: FxHashMap<Address, Account> = FxHashMap::default();
    cache.insert(
        SENDER,
        Account::new(
            U256::from(10u64).pow(U256::from(18u64)),
            Code::from_bytecode(Bytes::new(), &NativeCrypto),
            0,
            FxHashMap::default(),
        ),
    );
    cache.insert(
        SLOTNUM_READER,
        Account::new(
            U256::zero(),
            Code::from_bytecode(Bytes::from_static(&SLOTNUM_READER_CODE), &NativeCrypto),
            0,
            FxHashMap::default(),
        ),
    );
    cache.insert(
        GASLIMIT_READER,
        Account::new(
            U256::zero(),
            Code::from_bytecode(Bytes::from_static(&GASLIMIT_READER_CODE), &NativeCrypto),
            0,
            FxHashMap::default(),
        ),
    );
    cache.insert(
        BLOBBASEFEE_READER,
        Account::new(
            U256::zero(),
            Code::from_bytecode(Bytes::from_static(&BLOBBASEFEE_READER_CODE), &NativeCrypto),
            0,
            FxHashMap::default(),
        ),
    );
    (
        GeneralizedDatabase::new_with_account_state(Arc::new(vm_db), cache),
        header,
    )
}

fn read_slot_number() -> GenericTransaction {
    GenericTransaction {
        from: SENDER,
        to: ethrex_common::types::TxKind::Call(SLOTNUM_READER),
        ..Default::default()
    }
}

/// Simulates a call to `SLOTNUM_READER` on an Amsterdam header carrying
/// `slot_number` and returns the slot the environment ended up with.
fn simulated_slot_number(slot_number: Option<u64>) -> U256 {
    let (mut db, header) = amsterdam_db_and_header(slot_number);
    let result = LEVM::simulate_tx_from_generic(
        &read_slot_number(),
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect("simulation must not error");
    match result {
        ExecutionResult::Success { output, .. } => U256::from_big_endian(&output),
        other => panic!("expected SLOTNUM call to succeed, got {other:?}"),
    }
}

#[test]
fn simulation_tolerates_missing_slot_number_on_amsterdam() {
    // This used to fail with "slot_number must be present in Amsterdam+
    // blocks" while the execution env builder defaulted the same header's slot
    // to zero and ran the transaction. Asserting on the value read by SLOTNUM
    // pins simulation to that same zero default, not merely to "not an error".
    assert_eq!(
        simulated_slot_number(None),
        U256::zero(),
        "a missing slot_number must reach SLOTNUM as zero, like execution does"
    );
}

#[test]
fn simulation_uses_the_slot_number_when_present() {
    assert_eq!(
        simulated_slot_number(Some(1234)),
        U256::from(1234u64),
        "SLOTNUM must read the header's slot_number"
    );
}

/// Simulates a call to `GASLIMIT_READER` and returns the block gas limit the
/// environment ended up with. `gas` is the call object's own gas field, left
/// unset when `None`.
fn simulated_block_gas_limit(gas: Option<u64>) -> U256 {
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let tx = GenericTransaction {
        from: SENDER,
        to: ethrex_common::types::TxKind::Call(GASLIMIT_READER),
        gas,
        ..Default::default()
    };
    let result = LEVM::simulate_tx_from_generic(
        &tx,
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect("simulation must not error");
    match result {
        ExecutionResult::Success { output, .. } => U256::from_big_endian(&output),
        other => panic!("expected GASLIMIT call to succeed, got {other:?}"),
    }
}

#[test]
fn simulation_reports_the_header_gas_limit_to_gaslimit() {
    // The simulation env used to set `block_gas_limit` to `i64::MAX` in order to
    // skip the block gas-allowance check. That field is what opcode 0x45 pushes,
    // so eth_call reported 2^63-1 where the other five clients reported the
    // header's limit, and any contract budgeting against GASLIMIT read nonsense
    // under simulation. The bypass now has its own flag.
    assert_eq!(
        simulated_block_gas_limit(Some(0x200000)),
        U256::from(BLOCK_GAS_LIMIT),
        "GASLIMIT under eth_call must equal the header's gas limit"
    );
}

#[test]
fn simulation_still_runs_a_call_asking_for_more_gas_than_the_block_allows() {
    // The other half of the contract: keeping `block_gas_limit` honest must not
    // reintroduce the gas-allowance rejection that the `i64::MAX` hack was there
    // to avoid. A call may ask for more gas than a block could ever hold.
    assert_eq!(
        simulated_block_gas_limit(Some(BLOCK_GAS_LIMIT * 2)),
        U256::from(BLOCK_GAS_LIMIT),
        "an over-limit `gas` must still run, and still see the real GASLIMIT"
    );
}

/// A call object sent from `GASLIMIT_READER`, an account that holds code. This is
/// the shape EIP-3607 rejects when the transaction is a real, signed one.
fn call_from_a_contract_account(gas: Option<u64>) -> GenericTransaction {
    GenericTransaction {
        from: GASLIMIT_READER,
        to: TxKind::Call(GASLIMIT_READER),
        gas,
        ..Default::default()
    }
}

#[test]
fn simulation_allows_a_contract_as_the_sender() {
    // EIP-3607 rejects a sender that holds code because a contract has no private
    // key, so no valid signature should exist for its address. A simulated call
    // carries no signature and its `from` is just an assertion by the caller, so
    // the rule protects nothing here and simulation must answer instead of
    // rejecting. Simulating a call whose sender is a contract is routine: a smart
    // contract wallet previewing its own transaction does exactly this.
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let result = LEVM::simulate_tx_from_generic(
        &call_from_a_contract_account(None),
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect("a sender holding code must not be rejected under simulation");
    assert!(
        matches!(result, ExecutionResult::Success { .. }),
        "expected the call to run, got {result:?}"
    );
}

/// Runs `eth_createAccessList`'s path over `tx` and returns its result.
fn access_list_result(tx: GenericTransaction) -> ExecutionResult {
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let (result, _access_list) =
        LEVM::create_access_list(tx, &header, &mut db, VMType::L1, &NativeCrypto)
            .expect("access list creation must not error");
    result
}

#[test]
fn access_list_creation_allows_a_contract_as_the_sender() {
    // Access list creation is a simulation too, and the same callers use it with a
    // contract as `from`. It shares the env builder with the other simulation RPCs,
    // so it gets the same relaxation.
    let result = access_list_result(call_from_a_contract_account(None));
    assert!(
        matches!(result, ExecutionResult::Success { .. }),
        "expected the call to run, got {result:?}"
    );
}

#[test]
fn access_list_creation_runs_a_call_asking_for_more_gas_than_the_block_allows() {
    // This used to fail the block gas-allowance check while `eth_call` and
    // `eth_estimateGas` answered the very same call object, since the relaxation
    // was opted into per caller and this path never opted in. Tools that pass the
    // block gas limit as `gas` hit it routinely. The sender here is an EOA, so the
    // gas allowance is the only thing under test.
    let tx = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        gas: Some(BLOCK_GAS_LIMIT * 2),
        ..Default::default()
    };
    let result = access_list_result(tx);
    assert!(
        matches!(result, ExecutionResult::Success { .. }),
        "expected the call to run, got {result:?}"
    );
}

#[test]
fn simulation_allows_a_zero_blob_fee_cap() {
    // A call object opts out of blob fees by passing `maxFeePerBlobGas: 0`, the same
    // way it opts out of gas fees by passing no gas price. That must not be rejected
    // for undercutting the block's blob base fee, which has a floor of 1 even when
    // the block carries no excess blob gas: the relaxation has to lower the blob base
    // fee the check reads, not the excess that fee was derived from.
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let mut versioned_hash = [0u8; 32];
    // VERSIONED_HASH_VERSION_KZG, so the hash still passes the blob validations that
    // a zero fee cap has no business bypassing.
    versioned_hash[0] = 0x01;
    let tx = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        max_fee_per_blob_gas: Some(U256::zero()),
        blob_versioned_hashes: vec![H256(versioned_hash)],
        ..Default::default()
    };
    let result = LEVM::simulate_tx_from_generic(
        &tx,
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect("a zero blob fee cap must not be rejected under simulation");
    assert!(
        matches!(result, ExecutionResult::Success { .. }),
        "expected the call to run, got {result:?}"
    );
}

/// A call that carries `maxFeePerBlobGas` and no blob hashes.
fn call_with_blob_fee_cap(cap: U256) -> GenericTransaction {
    GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        max_fee_per_blob_gas: Some(cap),
        ..Default::default()
    }
}

#[test]
fn simulation_rejects_a_blob_fee_cap_without_blob_hashes() {
    // A blob fee cap only describes a blob transaction, which needs at least one blob
    // hash, so a cap alone makes the request invalid at every fork.
    for cap in [U256::zero(), U256::one()] {
        let (mut db, header) = amsterdam_db_and_header(Some(0));
        let tx = call_with_blob_fee_cap(cap);
        let err = LEVM::simulate_tx_from_generic(
            &tx,
            &header,
            &mut db,
            VMType::L1,
            &NativeCrypto,
            None,
            ExecutionGasCap::Enforced,
        )
        .expect_err("a blob fee cap without blob hashes must be rejected");
        assert!(
            matches!(&err, EvmError::Transaction(msg) if msg.contains(&TxValidationError::Type3TxZeroBlobs.to_string())),
            "expected a zero-blobs error, got {err:?}"
        );
        let (mut db, header) = amsterdam_db_and_header(Some(0));
        let err = LEVM::create_access_list(
            call_with_blob_fee_cap(cap),
            &header,
            &mut db,
            VMType::L1,
            &NativeCrypto,
        )
        .expect_err("a blob fee cap without blob hashes must be rejected");
        assert!(
            matches!(
                err,
                VMError::TxValidation(ref e) if matches!(e.as_ref(), TxValidationError::Type3TxZeroBlobs)
            ),
            "expected a zero-blobs error, got {err:?}"
        );
    }
}

#[test]
fn simulation_rejects_a_blob_fee_cap_before_cancun() {
    let chain_config = ChainConfig {
        shanghai_time: Some(0),
        ..Default::default()
    };
    let (mut db, header) = db_and_header(chain_config, None);
    let tx = call_with_blob_fee_cap(U256::one());
    let err = LEVM::simulate_tx_from_generic(
        &tx,
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect_err("a blob fee cap before Cancun must be rejected");
    assert!(
        matches!(&err, EvmError::Transaction(msg) if msg.contains(&TxValidationError::Type3TxPreFork.to_string())),
        "expected a type-3 pre-fork error, got {err:?}"
    );
}

/// Simulates a call to `BLOBBASEFEE_READER` and returns the blob base fee it reads.
fn simulated_blob_base_fee(
    max_fee_per_blob_gas: Option<U256>,
    blob_versioned_hashes: Vec<H256>,
) -> U256 {
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let tx = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(BLOBBASEFEE_READER),
        max_fee_per_blob_gas,
        blob_versioned_hashes,
        ..Default::default()
    };
    let result = LEVM::simulate_tx_from_generic(
        &tx,
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect("simulation must not error");
    match result {
        ExecutionResult::Success { output, .. } => U256::from_big_endian(&output),
        other => panic!("expected BLOBBASEFEE call to succeed, got {other:?}"),
    }
}

#[test]
fn simulation_runs_a_blob_call_with_hashes_and_a_cap() {
    let mut versioned_hash = [0u8; 32];
    versioned_hash[0] = 0x01;
    assert_eq!(
        simulated_blob_base_fee(Some(U256::one()), vec![H256(versioned_hash)]),
        U256::one()
    );
}

/// Asserts that simulating `tx` on a block built from `chain_config` fails with `want`.
fn assert_simulation_rejects(
    chain_config: ChainConfig,
    tx: GenericTransaction,
    want: TxValidationError,
) {
    let (mut db, header) = db_and_header(chain_config, None);
    let err = LEVM::simulate_tx_from_generic(
        &tx,
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect_err("the call must be rejected");
    assert!(
        matches!(&err, EvmError::Transaction(msg) if msg.contains(&want.to_string())),
        "expected {want:?}, got {err:?}"
    );
}

#[test]
fn simulation_rejects_fields_before_their_block_scheduled_fork() {
    // The test header is block 1, so a fork scheduled at block 2 is not active yet.
    let pre_fork = ChainConfig {
        berlin_block: Some(2),
        london_block: Some(2),
        ..Default::default()
    };
    let with_access_list = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        access_list: vec![AccessListEntry {
            address: GASLIMIT_READER,
            storage_keys: vec![],
        }],
        ..Default::default()
    };
    assert_simulation_rejects(
        pre_fork,
        with_access_list.clone(),
        TxValidationError::Type1TxPreFork,
    );
    let with_priority_fee = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        max_priority_fee_per_gas: Some(U256::zero()),
        ..Default::default()
    };
    assert_simulation_rejects(
        pre_fork,
        with_priority_fee.clone(),
        TxValidationError::Type2TxPreFork,
    );
    let with_max_fee = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        max_fee_per_gas: Some(U256::zero()),
        ..Default::default()
    };
    assert_simulation_rejects(pre_fork, with_max_fee, TxValidationError::Type2TxPreFork);

    // At the fork block both fields are valid.
    let at_fork = ChainConfig {
        berlin_block: Some(1),
        london_block: Some(1),
        ..Default::default()
    };
    for tx in [with_access_list, with_priority_fee] {
        let (mut db, header) = db_and_header(at_fork, None);
        let result = LEVM::simulate_tx_from_generic(
            &tx,
            &header,
            &mut db,
            VMType::L1,
            &NativeCrypto,
            None,
            ExecutionGasCap::Enforced,
        )
        .expect("the field is valid once its fork is active");
        assert!(
            matches!(result, ExecutionResult::Success { .. }),
            "expected the call to run, got {result:?}"
        );
    }
}

#[test]
fn create_access_list_rejects_a_block_before_berlin() {
    // A plain call sets no fork-gated field, but the access list it would return
    // does not exist before Berlin. The test header is block 1.
    let call = GenericTransaction {
        from: SENDER,
        to: TxKind::Call(GASLIMIT_READER),
        ..Default::default()
    };
    let pre_berlin = ChainConfig {
        berlin_block: Some(2),
        ..Default::default()
    };
    let (mut db, header) = db_and_header(pre_berlin, None);
    let err = LEVM::create_access_list(call.clone(), &header, &mut db, VMType::L1, &NativeCrypto)
        .expect_err("the request must be rejected before Berlin");
    assert!(
        matches!(
            err,
            VMError::TxValidation(ref e) if matches!(e.as_ref(), TxValidationError::Type1TxPreFork)
        ),
        "expected Type1TxPreFork, got {err:?}"
    );

    let at_berlin = ChainConfig {
        berlin_block: Some(1),
        ..Default::default()
    };
    let (mut db, header) = db_and_header(at_berlin, None);
    LEVM::create_access_list(call, &header, &mut db, VMType::L1, &NativeCrypto)
        .expect("the request is valid once Berlin is active");
}

#[test]
fn simulation_treats_blob_hashes_without_a_cap_as_a_blob_call() {
    let call_with_hashes = |hash: H256| GenericTransaction {
        from: SENDER,
        to: TxKind::Call(BLOBBASEFEE_READER),
        blob_versioned_hashes: vec![hash],
        ..Default::default()
    };
    let mut valid_hash = [0u8; 32];
    valid_hash[0] = 0x01;

    // Before Cancun the hashes alone make the call invalid.
    let pre_cancun = ChainConfig {
        shanghai_time: Some(0),
        ..Default::default()
    };
    assert_simulation_rejects(
        pre_cancun,
        call_with_hashes(H256(valid_hash)),
        TxValidationError::Type3TxPreFork,
    );

    // From Cancun they get the normal blob validation.
    let (mut db, header) = amsterdam_db_and_header(Some(0));
    let err = LEVM::simulate_tx_from_generic(
        &call_with_hashes(H256::zero()),
        &header,
        &mut db,
        VMType::L1,
        &NativeCrypto,
        None,
        ExecutionGasCap::Enforced,
    )
    .expect_err("a hash without the KZG version byte must be rejected");
    assert!(
        matches!(&err, EvmError::Transaction(msg) if msg.contains(&TxValidationError::Type3TxInvalidBlobVersionedHash.to_string())),
        "expected an invalid versioned hash error, got {err:?}"
    );

    // A valid call runs with a zero cap, so the blob base fee is zeroed as for an
    // explicit zero cap.
    assert_eq!(
        simulated_blob_base_fee(None, vec![H256(valid_hash)]),
        U256::zero()
    );
}

/// A chain at each fork from Paris to Amsterdam.
fn chains_by_fork() -> [ChainConfig; 6] {
    let paris = ChainConfig::default();
    let shanghai = ChainConfig {
        shanghai_time: Some(0),
        ..paris
    };
    let cancun = ChainConfig {
        cancun_time: Some(0),
        ..shanghai
    };
    let prague = ChainConfig {
        prague_time: Some(0),
        ..cancun
    };
    let osaka = ChainConfig {
        osaka_time: Some(0),
        ..prague
    };
    let amsterdam = ChainConfig {
        amsterdam_time: Some(0),
        ..osaka
    };
    [paris, shanghai, cancun, prague, osaka, amsterdam]
}

/// A call object with `fields` in it, parsed from JSON as an RPC request is.
fn call_with_json_fields(fields: &str) -> GenericTransaction {
    serde_json::from_str(&format!(
        r#"{{"from":"{SENDER:#x}","to":"{GASLIMIT_READER:#x}"{fields}}}"#
    ))
    .expect("the call object parses")
}

/// Clients send `blobVersionedHashes: []` with calls that have no blob, so on its own it does
/// not make the call a blob transaction, at any fork. Neither does `type`, which calls ignore.
#[test]
fn simulation_runs_a_call_with_an_empty_blob_hash_list_and_no_blob_fields() {
    let omitted = call_with_json_fields("");
    let empty = call_with_json_fields(r#","blobVersionedHashes":[]"#);
    assert_eq!(empty, omitted);

    for chain_config in chains_by_fork() {
        for call in [
            empty.clone(),
            call_with_json_fields(r#","blobVersionedHashes":[],"blobs":[]"#),
            call_with_json_fields(r#","blobVersionedHashes":[],"type":"0x3""#),
        ] {
            let (mut db, header) = db_and_header(chain_config, None);
            let simulated = LEVM::simulate_tx_from_generic(
                &call,
                &header,
                &mut db,
                VMType::L1,
                &NativeCrypto,
                None,
                ExecutionGasCap::Enforced,
            )
            .expect("the call is not a blob transaction");
            let (mut db, header) = db_and_header(chain_config, None);
            let (with_list, _) =
                LEVM::create_access_list(call, &header, &mut db, VMType::L1, &NativeCrypto)
                    .expect("the call is not a blob transaction");
            for result in [simulated, with_list] {
                assert!(
                    matches!(result, ExecutionResult::Success { .. }),
                    "expected the call to run, got {result:?}"
                );
            }
        }
    }

    // The call reads the block's blob base fee, which has a floor of 1. A blob call without a
    // cap reads zero instead.
    assert_eq!(simulated_blob_base_fee(None, vec![]), U256::one());
}

/// A blob fee cap or a blob makes the call a blob transaction, which no fork allows without a
/// blob hash: blob transactions start at Cancun and carry at least one. An authorization list
/// beside them does not hide them.
#[test]
fn simulation_rejects_a_blob_call_without_blob_hashes_at_every_fork() {
    for chain_config in chains_by_fork() {
        let want = if chain_config.cancun_time.is_none() {
            TxValidationError::Type3TxPreFork
        } else {
            TxValidationError::Type3TxZeroBlobs
        };
        for blob_fields in [
            r#","blobVersionedHashes":[],"maxFeePerBlobGas":"0x1""#,
            r#","blobVersionedHashes":[],"maxFeePerBlobGas":"0x0""#,
            r#","blobVersionedHashes":[],"blobs":["0x00"]"#,
            r#","maxFeePerBlobGas":"0x1""#,
            r#","blobs":["0x00"]"#,
        ] {
            for authorization_list in ["", r#","authorizationList":[]"#] {
                let call = call_with_json_fields(&format!("{blob_fields}{authorization_list}"));
                assert_simulation_rejects(chain_config, call.clone(), want.clone());
                let (mut db, header) = db_and_header(chain_config, None);
                let err =
                    LEVM::create_access_list(call, &header, &mut db, VMType::L1, &NativeCrypto)
                        .expect_err("the call must be rejected");
                assert_eq!(err, want.clone().into());
            }
        }
    }
}

/// The priority fee of a call object can be too large to add the base fee to in a `u64`. The
/// price is then the fee cap, if that fits a `u64`, as for any sum above it.
#[test]
fn simulated_gas_price_is_the_fee_cap_when_the_fees_do_not_add_up_in_a_u64() {
    const BASE_FEE: u64 = 1_000_000_000;
    let price = |max_priority_fee_per_gas: Option<u64>, max_fee_per_gas: Option<u64>| {
        let tx = GenericTransaction {
            max_priority_fee_per_gas: max_priority_fee_per_gas.map(U256::from),
            max_fee_per_gas: max_fee_per_gas.map(U256::from),
            ..Default::default()
        };
        calculate_gas_price_for_generic(&tx, BASE_FEE)
    };
    for cap in [1, BASE_FEE, u64::MAX] {
        for tip in [u64::MAX, u64::MAX - BASE_FEE + 1] {
            assert_eq!(price(Some(tip), Some(cap)), U256::from(cap), "{tip} {cap}");
        }
    }
    assert_eq!(price(Some(u64::MAX), None), U256::zero());
    // The largest priority fee whose sum still fits, and a small one.
    assert_eq!(
        price(Some(u64::MAX - BASE_FEE), Some(u64::MAX)),
        U256::from(u64::MAX)
    );
    assert_eq!(price(Some(2), Some(u64::MAX)), U256::from(BASE_FEE + 2));
}

/// A sum above a `u64` is the price when the fee cap allows it. One that does not fit in a
/// `U256` either is above any fee cap, so the price is the fee cap.
#[test]
fn simulated_gas_price_is_the_fee_cap_when_the_fees_do_not_add_up_in_a_u256() {
    const BASE_FEE: u64 = 1_000_000_000;
    let price = |max_priority_fee_per_gas: U256, max_fee_per_gas: U256| {
        let tx = GenericTransaction {
            max_priority_fee_per_gas: Some(max_priority_fee_per_gas),
            max_fee_per_gas: Some(max_fee_per_gas),
            ..Default::default()
        };
        calculate_gas_price_for_generic(&tx, BASE_FEE)
    };
    assert_eq!(
        price(U256::from(u64::MAX), U256::MAX),
        U256::from(u64::MAX) + U256::from(BASE_FEE)
    );
    for cap in [U256::one(), U256::from(u64::MAX) + 1, U256::MAX] {
        assert_eq!(price(U256::MAX, cap), cap);
    }
}
