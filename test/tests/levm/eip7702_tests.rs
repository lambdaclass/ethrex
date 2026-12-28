//! EIP-7702 Delegation Gas Tests
//!
//! These tests verify the correct gas accounting for EIP-7702 delegated accounts.
//!
//! Key insight: The delegation resolution gas cost (cold/warm access to delegated address)
//! should ONLY be charged during CALL opcodes, NOT during the initial transaction setup.
//!
//! EIP-7702 specifies delegation resolution for "opcodes which get code" (CALL, CALLCODE,
//! DELEGATECALL, STATICCALL, EXTCODESIZE, EXTCODECOPY, EXTCODEHASH). The initial transaction
//! is not an opcode, so it shouldn't charge EIP-2929 access costs for delegation resolution.
//!
//! The delegated address IS added to accessed_addresses (warming it for subsequent calls),
//! but without charging the cold access cost at transaction setup time.
use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::{
    Address, U256,
    constants::EMPTY_TRIE_HASH,
    types::{Account, BlockHeader, Code, Fork, LegacyTransaction, Transaction, TxKind},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment,
    constants::{SET_CODE_DELEGATION_BYTES, TX_BASE_COST},
    db::gen_db::GeneralizedDatabase,
    errors::{TxValidationError, VMError},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_storage::Store;
use ethrex_vm::DynVmDatabase;
use once_cell::sync::OnceCell;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use super::test_db::TestDatabase;

/// Creates EIP-7702 delegation bytecode: 0xef0100 || address
fn create_delegation_code(target: Address) -> Bytes {
    let mut code = SET_CODE_DELEGATION_BYTES.to_vec();
    code.extend_from_slice(target.as_bytes());
    Bytes::from(code)
}

/// Simple bytecode that just returns (STOP opcode)
fn simple_return_code() -> Bytes {
    Bytes::from(vec![0x00]) // STOP
}

/// Creates an in-memory database with given accounts
fn setup_db(accounts: FxHashMap<Address, Account>) -> GeneralizedDatabase {
    let in_memory_db = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
    let header = BlockHeader {
        state_root: *EMPTY_TRIE_HASH,
        ..Default::default()
    };
    let store: DynVmDatabase = Box::new(StoreVmDatabase::new(in_memory_db, header).unwrap());
    GeneralizedDatabase::new_with_account_state(Arc::new(store), accounts)
}

/// Creates a basic environment for Prague fork (EIP-7702 enabled)
fn create_environment(sender: Address, gas_limit: u64) -> Environment {
    Environment {
        origin: sender,
        gas_limit,
        gas_price: U256::from(1),
        block_gas_limit: u64::MAX,
        config: EVMConfig::new(Fork::Prague, EVMConfig::canonical_values(Fork::Prague)),
        ..Default::default()
    }
}

/// Helper to create a LegacyTransaction
fn create_legacy_tx(nonce: u64, gas: u64, to: Address, value: U256, data: Bytes) -> Transaction {
    Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(1),
        gas,
        to: TxKind::Call(to),
        value,
        data,
        v: U256::zero(),
        r: U256::zero(),
        s: U256::zero(),
        inner_hash: OnceCell::new(),
        sender_cache: OnceCell::new(),
        verified_digest: Default::default(),
    })
}

/// Test: Initial transaction to delegated account does NOT charge cold access for delegation target
///
/// Setup:
/// - Account A (delegated): bytecode = 0xef0100 || B's address
/// - Account B (target): bytecode = STOP (0x00)
/// - Sender with enough balance
///
/// When a transaction is sent TO account A:
/// - The delegation is resolved and B's code is executed
/// - B is added to accessed_addresses (for warming)
/// - But the cold access cost (2600 gas) for B is NOT charged
///
/// This test verifies the gas consumed matches expected (without cold access cost).
#[test]
fn test_initial_tx_to_delegated_account_no_cold_access_charge() {
    // Use addresses outside precompile range (1-9) to avoid unintended side effects
    let sender = Address::from_low_u64_be(0x100);
    let delegated_account = Address::from_low_u64_be(0x200); // Account A
    let target_account = Address::from_low_u64_be(0x300); // Account B

    // Create accounts
    let mut accounts = FxHashMap::default();

    // Sender with balance
    accounts.insert(
        sender,
        Account {
            info: ethrex_common::types::AccountInfo {
                balance: U256::from(10_000_000),
                nonce: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Delegated account (A) - points to target (B)
    let delegation_code =
        Code::from_bytecode(create_delegation_code(target_account), &NativeCrypto);
    accounts.insert(
        delegated_account,
        Account {
            info: ethrex_common::types::AccountInfo {
                code_hash: delegation_code.hash,
                ..Default::default()
            },
            code: delegation_code,
            ..Default::default()
        },
    );

    // Target account (B) - simple code
    let target_code = Code::from_bytecode(simple_return_code(), &NativeCrypto);
    accounts.insert(
        target_account,
        Account {
            info: ethrex_common::types::AccountInfo {
                code_hash: target_code.hash,
                ..Default::default()
            },
            code: target_code,
            ..Default::default()
        },
    );

    let mut db = setup_db(accounts);
    let gas_limit = 100_000u64;
    let env = create_environment(sender, gas_limit);

    let tx = create_legacy_tx(0, gas_limit, delegated_account, U256::zero(), Bytes::new());

    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("Failed to create VM");

    let result = vm.execute().expect("Execution failed");

    // The gas used should NOT include COLD_ADDRESS_ACCESS_COST for the target account.
    // Base transaction cost is 21000, plus minimal execution cost.
    // If cold access was incorrectly charged, we'd see an extra 2600 gas.
    let gas_used = result.gas_used;

    // With empty calldata and STOP bytecode, gas should be exactly the intrinsic tx cost.
    // If delegation cold access was incorrectly charged, gas_used would be 21000 + 2600 = 23600.
    assert_eq!(
        gas_used, TX_BASE_COST,
        "Gas used ({}) != expected ({}). \
         Cold access should NOT be charged at transaction setup.",
        gas_used, TX_BASE_COST,
    );

    // Verify the transaction succeeded (delegation resolution worked)
    assert!(
        result.is_success(),
        "Transaction should succeed with delegated code execution"
    );
}

/// Test: Verify delegated address is added to accessed_addresses after resolution
///
/// After a transaction to a delegated account, the delegation target should be
/// in accessed_addresses (warming it for subsequent operations within the same tx).
#[test]
fn test_delegated_address_is_warmed_after_resolution() {
    // Use addresses outside precompile range (1-9) to avoid unintended side effects
    let sender = Address::from_low_u64_be(0x100);
    let delegated_account = Address::from_low_u64_be(0x200);
    let target_account = Address::from_low_u64_be(0x300);

    let mut accounts = FxHashMap::default();

    accounts.insert(
        sender,
        Account {
            info: ethrex_common::types::AccountInfo {
                balance: U256::from(10_000_000),
                nonce: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Delegated account points to target
    let delegation_code =
        Code::from_bytecode(create_delegation_code(target_account), &NativeCrypto);
    accounts.insert(
        delegated_account,
        Account {
            info: ethrex_common::types::AccountInfo {
                code_hash: delegation_code.hash,
                ..Default::default()
            },
            code: delegation_code,
            ..Default::default()
        },
    );

    // Target account with STOP
    let target_code = Code::from_bytecode(simple_return_code(), &NativeCrypto);
    accounts.insert(
        target_account,
        Account {
            info: ethrex_common::types::AccountInfo {
                code_hash: target_code.hash,
                ..Default::default()
            },
            code: target_code,
            ..Default::default()
        },
    );

    let mut db = setup_db(accounts);
    let gas_limit = 100_000u64;
    let env = create_environment(sender, gas_limit);

    let tx = create_legacy_tx(0, gas_limit, delegated_account, U256::zero(), Bytes::new());

    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("Failed to create VM");

    let result = vm.execute().expect("Execution failed");
    assert!(result.is_success());

    // After execution, target_account should be in accessed_addresses
    // This verifies the delegation resolution warmed the target address
    let is_accessed = vm.substate.is_address_accessed(&target_account);
    assert!(
        is_accessed,
        "Target account should be in accessed_addresses after delegation resolution"
    );
}

/// Test: Verify the delegation code format is correctly detected
#[test]
fn test_delegation_code_format() {
    let target = Address::from_low_u64_be(0xDEADBEEF);
    let code = create_delegation_code(target);

    // Should be exactly 23 bytes (3 prefix + 20 address)
    assert_eq!(code.len(), 23, "Delegation code should be 23 bytes");

    // Should start with 0xef0100
    assert_eq!(
        &code[0..3],
        &SET_CODE_DELEGATION_BYTES,
        "Should have EIP-7702 prefix"
    );

    // Should contain the target address
    let extracted_addr = Address::from_slice(&code[3..23]);
    assert_eq!(extracted_addr, target, "Should contain target address");
}

fn account_with_code(code: Bytes, balance: u64) -> Account {
    let code = Code::from_bytecode(code, &NativeCrypto);
    Account {
        info: ethrex_common::types::AccountInfo {
            code_hash: code.hash,
            balance: U256::from(balance),
            ..Default::default()
        },
        code,
        ..Default::default()
    }
}

/// Code that calls `callee` twice with `opcode`, so its code is first loaded from the store and
/// then found in the cache, and returns the two success flags.
fn call_twice(opcode: u8, callee: Address) -> Bytes {
    const CALL: u8 = 0xf1;
    const CALLCODE: u8 = 0xf2;
    let mut code = Vec::new();
    for offset in [0x00, 0x20] {
        // Return and argument ranges, all empty. No PUSH0, which Paris does not have.
        code.extend_from_slice(&[0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0]);
        if matches!(opcode, CALL | CALLCODE) {
            code.extend_from_slice(&[0x60, 0]); // value
        }
        code.push(0x73); // PUSH20 callee
        code.extend_from_slice(callee.as_bytes());
        code.extend_from_slice(&[0x61, 0x27, 0x10, opcode]); // PUSH2 10_000
        code.extend_from_slice(&[0x60, offset, 0x52]); // MSTORE
    }
    code.extend_from_slice(&[0x60, 0x40, 0x60, 0, 0xf3]); // RETURN(0, 64)
    Bytes::from(code)
}

/// Runs a transaction to `to` at `fork` on `accounts` plus a funded sender. Returns its success,
/// gas used, output, and whether it accessed `watched`.
fn run_at_fork(
    fork: Fork,
    accounts: Vec<(Address, Account)>,
    to: Address,
    watched: Address,
) -> (bool, u64, Bytes, bool) {
    let sender = Address::from_low_u64_be(0x100);
    let mut accounts: FxHashMap<_, _> = accounts.into_iter().collect();
    accounts.insert(sender, account_with_code(Bytes::new(), 10_000_000));
    // Unlike `setup_db`, this leaves all code in the store until something loads it.
    let mut db = GeneralizedDatabase::new(Arc::new(TestDatabase { accounts }));
    assert!(db.codes.is_empty());
    let gas_limit = 200_000;
    let mut env = create_environment(sender, gas_limit);
    env.config = EVMConfig::new(fork, EVMConfig::canonical_values(fork));
    let tx = create_legacy_tx(0, gas_limit, to, U256::zero(), Bytes::new());
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .unwrap();
    let report = vm.execute().unwrap();
    let accessed = vm.substate.is_address_accessed(&watched);
    (
        report.is_success(),
        report.gas_used,
        report.output,
        accessed,
    )
}

const PRE_PRAGUE: [Fork; 3] = [Fork::Paris, Fork::Shanghai, Fork::Cancun];

/// Before Prague `0xef0100 || address` is ordinary code, whose first byte is an invalid opcode.
/// Calling it must cost what calling any other invalid code costs, and leave the address alone.
#[test]
fn delegation_code_is_ordinary_code_in_calls_before_prague() {
    let caller = Address::from_low_u64_be(0x400);
    let callee = Address::from_low_u64_be(0x200);
    let target = Address::from_low_u64_be(0x300);
    let words = |first: u8, second: u8| {
        let mut out = vec![0u8; 64];
        out[31] = first;
        out[63] = second;
        out
    };

    // CALL, CALLCODE, DELEGATECALL, STATICCALL
    for opcode in [0xf1, 0xf2, 0xf4, 0xfa] {
        let run = |fork, callee_code: Bytes| {
            let accounts = vec![
                (caller, account_with_code(call_twice(opcode, callee), 0)),
                (callee, account_with_code(callee_code, 0)),
                (target, account_with_code(simple_return_code(), 0)),
            ];
            run_at_fork(fork, accounts, caller, target)
        };
        for fork in PRE_PRAGUE {
            let (success, gas_used, output, accessed) = run(fork, create_delegation_code(target));
            assert!(success, "{opcode:#x} at {fork:?}");
            assert_eq!(output, words(0, 0), "{opcode:#x} at {fork:?} must halt");
            assert!(!accessed, "{opcode:#x} at {fork:?} warmed the target");
            let (_, invalid_gas_used, ..) = run(fork, Bytes::from(vec![0xfe; 23]));
            assert_eq!(gas_used, invalid_gas_used, "{opcode:#x} at {fork:?}");
        }
        for fork in [Fork::Prague, Fork::Osaka] {
            let (success, _, output, accessed) = run(fork, create_delegation_code(target));
            assert!(success && accessed, "{opcode:#x} at {fork:?}");
            assert_eq!(output, words(1, 1), "{opcode:#x} at {fork:?} must delegate");
        }
    }
}

#[test]
fn transaction_to_delegation_code_halts_before_prague() {
    let to = Address::from_low_u64_be(0x200);
    let target = Address::from_low_u64_be(0x300);
    let run = |fork| {
        let accounts = vec![
            (to, account_with_code(create_delegation_code(target), 0)),
            (target, account_with_code(simple_return_code(), 0)),
        ];
        run_at_fork(fork, accounts, to, target)
    };
    for fork in PRE_PRAGUE {
        let (success, gas_used, _, accessed) = run(fork);
        assert!(!success && !accessed, "{fork:?}");
        assert_eq!(gas_used, 200_000, "a halt at {fork:?} takes all the gas");
    }
    let (success, gas_used, _, accessed) = run(Fork::Prague);
    assert!(success && accessed);
    assert_eq!(gas_used, TX_BASE_COST);
}

/// EIP-3607 exempts delegated senders only since EIP-7702.
#[test]
fn sender_with_delegation_code_is_rejected_before_prague() {
    let sender = Address::from_low_u64_be(0x100);
    let target = Address::from_low_u64_be(0x300);
    for fork in [Fork::Paris, Fork::Shanghai, Fork::Cancun, Fork::Prague] {
        let mut accounts = FxHashMap::default();
        accounts.insert(
            sender,
            account_with_code(create_delegation_code(target), 10_000_000),
        );
        let mut db = setup_db(accounts);
        let mut env = create_environment(sender, 100_000);
        env.config = EVMConfig::new(fork, EVMConfig::canonical_values(fork));
        let tx = create_legacy_tx(0, 100_000, target, U256::zero(), Bytes::new());
        let result = VM::new(
            env,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .unwrap()
        .execute();
        if fork < Fork::Prague {
            let error = result.expect_err("the sender is a contract");
            assert!(
                matches!(
                    &error,
                    VMError::TxValidation(inner)
                        if matches!(**inner, TxValidationError::SenderNotEOA(a) if a == sender)
                ),
                "{fork:?}: {error:?}"
            );
        } else {
            assert!(result.unwrap().is_success());
        }
    }
}

/// EIP-7843: a transaction that reads the slot number is only reusable in a block with the same
/// one, so the read must be recorded.
#[test]
fn slotnum_is_recorded_as_a_block_environment_read() {
    let sender = Address::from_low_u64_be(0x100);
    let contract = Address::from_low_u64_be(0x200);
    // SLOTNUM; POP; STOP and PUSH1 0; POP; STOP
    for (code, reads_slot) in [
        (vec![0x4b, 0x50, 0x00], true),
        (vec![0x60, 0x00, 0x50, 0x00], false),
    ] {
        let mut accounts = FxHashMap::default();
        accounts.insert(sender, account_with_code(Bytes::new(), 10_000_000));
        accounts.insert(contract, account_with_code(Bytes::from(code), 0));
        let mut db = setup_db(accounts);
        db.tx_reads = Some(Default::default());
        let mut env = create_environment(sender, 100_000);
        env.config = EVMConfig::new(
            Fork::Amsterdam,
            EVMConfig::canonical_values(Fork::Amsterdam),
        );
        let tx = create_legacy_tx(0, 100_000, contract, U256::zero(), Bytes::new());
        let report = VM::new(
            env,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .unwrap()
        .execute()
        .unwrap();
        assert!(report.is_success());
        assert_eq!(db.tx_reads.unwrap().env.used_slot_number, reads_slot);
    }
}
