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
    precompiles::PrecompileMoves,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_storage::Store;
use ethrex_vm::DynVmDatabase;
use once_cell::sync::OnceCell;
use rustc_hash::FxHashMap;
use std::sync::Arc;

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

/// EIP-7702: "When a precompile address is the target of a delegation, the retrieved code is
/// considered empty". Neither the precompile nor the code its account may hold runs, for a
/// transaction to the delegating account and for each opcode that calls it.
#[test]
fn a_delegation_to_a_precompile_runs_no_code_whatever_its_account_holds() {
    let sender = Address::from_low_u64_be(0x1000);
    let delegating = Address::from_low_u64_be(0x2000);
    let caller = Address::from_low_u64_be(0x3000);
    // SHA256, which returns 32 bytes for empty input.
    let precompile = Address::from_low_u64_be(0x02);
    // PUSH1 32, PUSH0, RETURN: 32 zero bytes, and memory to pay for.
    let returns_a_word = Bytes::from_static(&[0x60, 0x20, 0x5f, 0xf3]);

    // Calls `delegating` with `opcode`, without value or input, and returns whether the call
    // succeeded and how many bytes it returned.
    let calling = |opcode: u8| -> Bytes {
        let zeros = if matches!(opcode, 0xf1 | 0xf2) { 5 } else { 4 };
        let mut code = vec![0x5f; zeros];
        code.push(0x73); // PUSH20 delegating
        code.extend_from_slice(delegating.as_bytes());
        code.extend_from_slice(&[0x61, 0xff, 0xff, opcode]); // PUSH2 0xffff, the call
        code.extend_from_slice(&[0x5f, 0x52, 0x3d, 0x60, 0x20, 0x52]); // the two words
        code.extend_from_slice(&[0x60, 0x40, 0x5f, 0xf3]); // RETURN(0, 64)
        code.into()
    };
    let run = |fork, opcode: Option<u8>, precompile_code: Bytes, overridden: bool| {
        let account = |balance: u64, code: Bytes| {
            let code = Code::from_bytecode(code, &NativeCrypto);
            Account::new(U256::from(balance), code, 0, FxHashMap::default())
        };
        let mut db = setup_db(FxHashMap::from_iter([
            (sender, account(u64::MAX, Bytes::new())),
            (delegating, account(0, create_delegation_code(precompile))),
            (caller, account(0, opcode.map(calling).unwrap_or_default())),
            (precompile, account(1, precompile_code)),
        ]));
        if overridden {
            db.precompile_moves = Some(Arc::new(PrecompileMoves::from_parts([], [precompile])));
        }
        let gas_limit = 1_000_000;
        let env = Environment {
            config: EVMConfig::new(fork, EVMConfig::canonical_values(fork)),
            ..create_environment(sender, gas_limit)
        };
        let to = opcode.map_or(delegating, |_| caller);
        let tx = create_legacy_tx(0, gas_limit, to, U256::zero(), Bytes::new());
        let tracer = LevmCallTracer::disabled();
        let mut vm = VM::new(env, &mut db, &tx, tracer, VMType::L1, &NativeCrypto, None)
            .expect("a valid transaction");
        let report = vm.execute().expect("the transaction executes");
        assert!(report.is_success(), "{fork:?}, {opcode:x?}: {report:?}");
        (report.output, report.gas_used)
    };
    let words = |success: u8, returned: u8| {
        let mut output = [0; 64];
        (output[31], output[63]) = (success, returned);
        Bytes::copy_from_slice(&output)
    };

    for fork in [Fork::Prague, Fork::Osaka, Fork::Amsterdam, Fork::Hegota] {
        for opcode in [None, Some(0xf1), Some(0xf2), Some(0xf4), Some(0xfa)] {
            let case = format!("{fork:?}, {opcode:x?}");
            let without_code = run(fork, opcode, Bytes::new(), false);
            let nothing_ran = opcode.map_or(Bytes::new(), |_| words(1, 0));
            assert_eq!(without_code.0, nothing_ran, "{case}");
            for code in [returns_a_word.clone(), create_delegation_code(caller)] {
                assert_eq!(run(fork, opcode, code, false), without_code, "{case}");
            }

            // In a simulation whose state overrides include the address, it is no precompile,
            // and its code runs.
            let (output, _) = run(fork, opcode, returns_a_word.clone(), true);
            let code_ran = opcode.map_or(Bytes::from_static(&[0; 32]), |_| words(1, 32));
            assert_eq!(output, code_ran, "{case}");
        }
    }
}
