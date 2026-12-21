//! EIP-7851: Code-Controlled EOA Delegation
//!
//! `SETSELFDELEGATE` (0xa7) records `0xef0101 || delegate` as the pending code of
//! the executing account and ends the frame, as `RETURN(0, 0)` would. The pending
//! code is written when the top-level frame (of a transaction, or of each EIP-8141
//! frame) ends without reverting or halting. `0xef0101 || delegate` executes like
//! an EIP-7702 designation, but the account's ECDSA key no longer signs
//! transactions or authorizations.
//!
//! EIP-8141's default code gives a sender without code the same delegation through
//! its set-delegate operation, a `SENDER` frame at the sender whose data is
//! `SET_DELEGATE_SELECTOR || delegate`.

use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    APPROVE_EXECUTION, APPROVE_PAYMENT, ATOMIC_BATCH_FLAG, Account, AuthorizationTuple,
    BlockHeader, Code, EIP1559Transaction, EIP7702Transaction, FRAME_RECEIPT_STATUS_FAILURE,
    FRAME_RECEIPT_STATUS_SKIPPED, FRAME_RECEIPT_STATUS_SUCCESS, FRAME_TX_SECP256K1_VERIFIER, Fork,
    Frame, FrameMode, FrameTransaction, SECP256K1_VERIFIER_GAS, SET_DELEGATE_DATA_LENGTH,
    SET_DELEGATE_SELECTOR, SET_KEY_DATA_MAX_LENGTH, SET_KEY_DATA_MIN_LENGTH, SET_KEY_SELECTOR,
    Transaction, TxKind, VOUCH_DATA_LENGTH, VOUCH_SELECTOR,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256, constants::EMPTY_TRIE_HASH};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::environment::{EVMConfig, Environment};
use ethrex_levm::errors::{ExecutionReport, TxValidationError, VMError};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::Store;
use ethrex_vm::DynVmDatabase;
use rustc_hash::FxHashMap;
use secp256k1::{Message as SecpMessage, PublicKey, SECP256K1, SecretKey};
use std::sync::Arc;

const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 1_000_000;

const SENDER: Address = Address::repeat_byte(0x10);
/// An EOA whose code is a delegation indicator.
const ACCOUNT: Address = Address::repeat_byte(0x20);
/// The wallet code `ACCOUNT` delegates to.
const WALLET: Address = Address::repeat_byte(0x30);
/// The delegate `SETSELFDELEGATE` installs.
const DELEGATE: Address = Address::repeat_byte(0x40);
const OTHER_DELEGATE: Address = Address::repeat_byte(0x41);
/// A contract that calls `ACCOUNT`.
const CALLER: Address = Address::repeat_byte(0x50);
/// A contract that reverts.
const REVERTER: Address = Address::repeat_byte(0x60);

const ECDSA_ENABLED: [u8; 3] = [0xef, 0x01, 0x00];
const ECDSA_DISABLED: [u8; 3] = [0xef, 0x01, 0x01];

/// A contract that calls `ACCOUNT` and reverts.
const MIDDLE: Address = Address::repeat_byte(0x70);

const SETSELFDELEGATE: u8 = 0xa7;
const STOP: u8 = 0x00;
const POP: u8 = 0x50;
const SSTORE: u8 = 0x55;
const ADDRESS: u8 = 0x30;
const RETURNDATASIZE: u8 = 0x3d;
const CALLDATALOAD: u8 = 0x35;
const REVERT: u8 = 0xfd;

/// `SETSELFDELEGATE_ACCESS_GAS` and `SETSELFDELEGATE_WRITE_GAS`.
const ACCESS_GAS: u64 = 100;
const WRITE_GAS: u64 = 9_000;

// ==================== Bytecode helpers ====================

fn indicator(prefix: [u8; 3], target: Address) -> Bytes {
    [&prefix[..], target.as_bytes()].concat().into()
}

fn push1(value: u8) -> Vec<u8> {
    vec![0x60, value]
}

fn push20(address: Address) -> Vec<u8> {
    [&[0x73][..], address.as_bytes()].concat()
}

/// `SETSELFDELEGATE(delegate)`, which ends the frame.
fn set_self_delegate(delegate: Address) -> Vec<u8> {
    [push20(delegate), vec![SETSELFDELEGATE]].concat()
}

/// `SETSELFDELEGATE` of the address in the first word of the call data.
fn set_self_delegate_from_calldata() -> Vec<u8> {
    [push1(0), vec![CALLDATALOAD, SETSELFDELEGATE]].concat()
}

/// The same code with `STOP` in place of `SETSELFDELEGATE`: everything but the
/// instruction, so the two differ in gas by what the instruction costs.
fn stop_with_calldata_on_the_stack() -> Vec<u8> {
    [push1(0), vec![CALLDATALOAD, STOP]].concat()
}

/// Stores the top of the stack at `slot`.
fn sstore_top(slot: u8) -> Vec<u8> {
    [push1(slot), vec![SSTORE]].concat()
}

fn revert_empty() -> Vec<u8> {
    [push1(0), push1(0), vec![REVERT]].concat()
}

/// Stores, at `slot`, the first three code bytes of the executing account, read
/// without following a delegation.
fn store_own_code_prefix(slot: u8) -> Vec<u8> {
    store_code_prefix(vec![ADDRESS], slot)
}

/// Stores, at `slot`, the first three code bytes of the account that `address`
/// pushes, read without following a delegation.
fn store_code_prefix(address: Vec<u8>, slot: u8) -> Vec<u8> {
    [
        // EXTCODECOPY(address, 0, 0, 3)
        push1(3),
        push1(0),
        push1(0),
        address,
        vec![0x3c],
        // MLOAD(0) >> 232
        push1(0),
        vec![0x51],
        push1(0xe8),
        vec![0x1c],
        sstore_top(slot),
    ]
    .concat()
}

/// `CALL` or `STATICCALL` of `target` with 100,000 gas and no data, leaving its
/// result on the stack. The caller keeps enough gas to store the result after an
/// exceptional halt of the callee.
fn call(opcode: u8, target: Address) -> Vec<u8> {
    let value = if opcode == 0xf1 { push1(0) } else { Vec::new() };
    [
        push1(0),
        push1(0),
        push1(0),
        push1(0),
        value,
        push20(target),
        vec![0x62, 0x01, 0x86, 0xa0, opcode],
    ]
    .concat()
}

/// `CALL` of `target` with 100,000 gas and `word` as its 32 bytes of data, leaving
/// its result on the stack.
fn call_with_word(target: Address, word: Address) -> Vec<u8> {
    [
        // MSTORE(0, word)
        push20(word),
        push1(0),
        vec![0x52],
        // CALL(100_000, target, 0, 0, 32, 0, 0)
        push1(0),
        push1(0),
        push1(32),
        push1(0),
        push1(0),
        push20(target),
        vec![0x62, 0x01, 0x86, 0xa0, 0xf1],
    ]
    .concat()
}

// ==================== Harness ====================

type SeededAccount = (Address, u64, Bytes);

fn seeded_db(accounts: &[SeededAccount]) -> GeneralizedDatabase {
    let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
    let header = BlockHeader {
        state_root: *EMPTY_TRIE_HASH,
        ..Default::default()
    };
    let store: DynVmDatabase = Box::new(StoreVmDatabase::new(store, header).unwrap());
    let mut cache: FxHashMap<Address, Account> = FxHashMap::default();
    for (address, nonce, code) in accounts {
        cache.insert(
            *address,
            Account::new(
                U256::from(10u64).pow(18.into()),
                Code::from_bytecode(code.clone(), &NativeCrypto),
                *nonce,
                FxHashMap::default(),
            ),
        );
    }
    GeneralizedDatabase::new_with_account_state(Arc::new(store), cache)
}

fn env(fork: Fork, origin: Address, gas_limit: u64) -> Environment {
    Environment {
        origin,
        gas_limit,
        config: EVMConfig::new(fork, EVMConfig::canonical_values(fork)),
        chain_id: U256::from(CHAIN_ID),
        base_fee_per_gas: U256::from(1),
        gas_price: U256::from(1),
        tx_max_fee_per_gas: Some(U256::from(1)),
        block_gas_limit: 30_000_000,
        ..Default::default()
    }
}

fn call_tx(to: Address) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: CHAIN_ID,
        nonce: 0,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: 1,
        gas_limit: GAS_LIMIT,
        to: TxKind::Call(to),
        ..Default::default()
    })
}

fn run(
    fork: Fork,
    origin: Address,
    accounts: &[SeededAccount],
    tx: &Transaction,
) -> (Result<ExecutionReport, VMError>, GeneralizedDatabase) {
    let mut db = seeded_db(accounts);
    let result = {
        let mut vm = VM::new(
            env(fork, origin, tx.gas_limit()),
            &mut db,
            tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("VM::new");
        vm.execute()
    };
    (result, db)
}

/// Sends a call from `SENDER` to `to` at Hegota.
fn run_call(accounts: &[SeededAccount], to: Address) -> (ExecutionReport, GeneralizedDatabase) {
    let mut seeded = accounts.to_vec();
    seeded.push((SENDER, 0, Bytes::new()));
    let (result, db) = run(Fork::Hegota, SENDER, &seeded, &call_tx(to));
    (result.expect("the transaction is valid"), db)
}

/// `ACCOUNT`, delegating to `WALLET`, and `WALLET` running `wallet_code`.
fn delegated_account(wallet_code: Vec<u8>) -> Vec<SeededAccount> {
    vec![
        (ACCOUNT, 0, indicator(ECDSA_ENABLED, WALLET)),
        (WALLET, 1, wallet_code.into()),
    ]
}

fn code_of(db: &mut GeneralizedDatabase, address: Address) -> Bytes {
    db.get_account_code(address).unwrap().code_bytes()
}

fn storage_slot(db: &GeneralizedDatabase, address: Address, slot: u8) -> U256 {
    db.current_accounts_state
        .get(&address)
        .and_then(|account| account.storage.get(&H256::from_low_u64_be(slot.into())))
        .copied()
        .unwrap_or_default()
}

// ==================== SETSELFDELEGATE in a transaction ====================

/// A contract that calls `ACCOUNT` once for each of `delegates`, with the
/// delegate as its data.
fn caller_of(delegates: &[Address]) -> Vec<u8> {
    let calls: Vec<u8> = delegates
        .iter()
        .flat_map(|delegate| [call_with_word(ACCOUNT, *delegate), vec![POP]].concat())
        .collect();
    [calls, vec![STOP]].concat()
}

/// What the `SETSELFDELEGATE`s of a transaction from `SENDER` to `CALLER`, running
/// `caller`, cost in total. `ACCOUNT` holds `account_code`, a delegation to
/// `WALLET`, whose code runs `SETSELFDELEGATE` of the address in its data, and
/// `others` are seeded too. The cost is the transaction's gas less that of the
/// same transaction with a wallet that stops in place of the instruction.
fn setselfdelegate_gas(account_code: Bytes, caller: Vec<u8>, others: &[SeededAccount]) -> u64 {
    let gas_with = |wallet: Vec<u8>| {
        let mut accounts = vec![
            (ACCOUNT, 0, account_code.clone()),
            (WALLET, 1, wallet.into()),
            (CALLER, 1, caller.clone().into()),
        ];
        accounts.extend_from_slice(others);
        let (report, _) = run_call(&accounts, CALLER);
        assert!(report.is_success(), "{report:?}");
        report.gas_used
    };
    gas_with(set_self_delegate_from_calldata()) - gas_with(stop_with_calldata_on_the_stack())
}

#[test]
fn setselfdelegate_disables_ecdsa_when_the_transaction_ends() {
    let (report, mut db) = run_call(&delegated_account(set_self_delegate(DELEGATE)), ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn setselfdelegate_ends_the_frame_with_empty_return_data() {
    // The wallet would store 1 at slot 0 after the instruction. The caller stores
    // the call's result at slot 0 and RETURNDATASIZE plus one at slot 1.
    let wallet = [
        set_self_delegate(DELEGATE),
        push1(1),
        sstore_top(0),
        vec![STOP],
    ]
    .concat();
    let caller = [
        call(0xf1, ACCOUNT),
        sstore_top(0),
        vec![RETURNDATASIZE],
        push1(1),
        vec![0x01],
        sstore_top(1),
        vec![STOP],
    ]
    .concat();
    let mut accounts = delegated_account(wallet);
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        storage_slot(&db, ACCOUNT, 0),
        U256::zero(),
        "the wallet stopped at the instruction"
    );
    assert_eq!(
        storage_slot(&db, CALLER, 0),
        U256::one(),
        "the call succeeded"
    );
    assert_eq!(storage_slot(&db, CALLER, 1), U256::one(), "no return data");
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn setselfdelegate_charges_the_access_and_the_write_for_a_new_indicator() {
    let gas = setselfdelegate_gas(
        indicator(ECDSA_ENABLED, WALLET),
        caller_of(&[DELEGATE]),
        &[],
    );
    assert_eq!(gas, ACCESS_GAS + WRITE_GAS);
}

#[test]
fn setselfdelegate_charges_the_write_to_disable_ecdsa_for_the_same_delegate() {
    // `0xef0101 || WALLET` differs from the `0xef0100 || WALLET` the account holds.
    let gas = setselfdelegate_gas(indicator(ECDSA_ENABLED, WALLET), caller_of(&[WALLET]), &[]);
    assert_eq!(gas, ACCESS_GAS + WRITE_GAS);
}

#[test]
fn setselfdelegate_charges_only_the_access_for_the_indicator_the_account_holds() {
    let gas = setselfdelegate_gas(indicator(ECDSA_DISABLED, WALLET), caller_of(&[WALLET]), &[]);
    assert_eq!(gas, ACCESS_GAS);
}

#[test]
fn setselfdelegate_charges_only_the_access_for_the_pending_indicator() {
    let gas = setselfdelegate_gas(
        indicator(ECDSA_ENABLED, WALLET),
        caller_of(&[DELEGATE, DELEGATE]),
        &[],
    );
    assert_eq!(gas, (ACCESS_GAS + WRITE_GAS) + ACCESS_GAS);
}

#[test]
fn setselfdelegate_charges_the_write_for_a_changed_pending_indicator() {
    let gas = setselfdelegate_gas(
        indicator(ECDSA_ENABLED, WALLET),
        caller_of(&[DELEGATE, OTHER_DELEGATE]),
        &[],
    );
    assert_eq!(gas, 2 * (ACCESS_GAS + WRITE_GAS));
}

#[test]
fn setselfdelegate_compares_with_the_pending_indicator_before_the_code() {
    // The second indicator equals the account's code but not the pending one.
    let gas = setselfdelegate_gas(
        indicator(ECDSA_DISABLED, WALLET),
        caller_of(&[DELEGATE, WALLET]),
        &[],
    );
    assert_eq!(gas, 2 * (ACCESS_GAS + WRITE_GAS));
}

#[test]
fn a_reverted_call_restores_the_pending_indicator_the_charge_compares_with() {
    // `MIDDLE` calls `ACCOUNT` with `DELEGATE` and reverts, which drops that pending
    // indicator, so the caller's own call with `DELEGATE` pays the write again.
    let middle = [call_with_word(ACCOUNT, DELEGATE), vec![POP], revert_empty()].concat();
    let caller = [
        call(0xf1, MIDDLE),
        vec![POP],
        call_with_word(ACCOUNT, DELEGATE),
        vec![POP, STOP],
    ]
    .concat();
    let gas = setselfdelegate_gas(
        indicator(ECDSA_ENABLED, WALLET),
        caller,
        &[(MIDDLE, 1, middle.into())],
    );
    assert_eq!(gas, 2 * (ACCESS_GAS + WRITE_GAS));
}

#[test]
fn setselfdelegate_does_not_access_its_delegate() {
    // The caller stores what `BALANCE(DELEGATE)` costs after the call: the same,
    // cold, cost as when the wallet stops instead.
    let caller = [
        call_with_word(ACCOUNT, DELEGATE),
        vec![POP, 0x5a],
        push20(DELEGATE),
        vec![0x31, POP, 0x5a, 0x90, 0x03],
        sstore_top(0),
        vec![STOP],
    ]
    .concat();
    let balance_gas = |wallet: Vec<u8>| {
        let accounts = vec![
            (ACCOUNT, 0, indicator(ECDSA_ENABLED, WALLET)),
            (WALLET, 1, wallet.into()),
            (CALLER, 1, caller.clone().into()),
        ];
        let (report, db) = run_call(&accounts, CALLER);
        assert!(report.is_success(), "{report:?}");
        storage_slot(&db, CALLER, 0)
    };
    let after_setselfdelegate = balance_gas(set_self_delegate_from_calldata());
    let without = balance_gas(stop_with_calldata_on_the_stack());
    assert_eq!(after_setselfdelegate, without);
    // PUSH20 + BALANCE + POP + GAS, with BALANCE above the warm access cost.
    assert!(after_setselfdelegate > U256::from(3 + ACCESS_GAS + 2 + 2));
}

#[test]
fn setselfdelegate_leaves_the_code_unchanged_until_the_transaction_ends() {
    // After the call, the caller stores the prefix of `ACCOUNT`'s code at slot 0.
    let caller = [
        call_with_word(ACCOUNT, DELEGATE),
        vec![POP],
        store_code_prefix(push20(ACCOUNT), 0),
        vec![STOP],
    ]
    .concat();
    let mut accounts = delegated_account(set_self_delegate_from_calldata());
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, CALLER, 0), U256::from(0xef0100));
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn setselfdelegate_to_the_zero_address_halts() {
    let (report, mut db) = run_call(
        &delegated_account(set_self_delegate(Address::zero())),
        ACCOUNT,
    );

    assert!(!report.is_success(), "{report:?}");
    assert_eq!(
        report.gas_used, GAS_LIMIT,
        "an exceptional halt uses all gas"
    );
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

#[test]
fn the_last_setselfdelegate_of_a_transaction_wins() {
    let mut accounts = delegated_account(set_self_delegate_from_calldata());
    accounts.push((CALLER, 1, caller_of(&[DELEGATE, OTHER_DELEGATE]).into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, OTHER_DELEGATE)
    );
}

#[test]
fn setselfdelegate_halts_in_an_account_without_a_delegation_indicator() {
    let contract: Bytes = [set_self_delegate(DELEGATE), vec![STOP]].concat().into();
    let (report, mut db) = run_call(&[(CALLER, 1, contract.clone())], CALLER);

    assert!(!report.is_success(), "{report:?}");
    assert_eq!(
        report.gas_used, GAS_LIMIT,
        "an exceptional halt uses all gas"
    );
    assert_eq!(code_of(&mut db, CALLER), contract);
}

#[test]
fn setselfdelegate_halts_in_a_static_context() {
    let wallet = [set_self_delegate(DELEGATE), vec![STOP]].concat();
    // Stores the STATICCALL result plus one.
    let caller = [call(0xfa, ACCOUNT), push1(1), vec![0x01], sstore_top(0)].concat();
    let mut accounts = delegated_account(wallet);
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, CALLER, 0), U256::one(), "the call failed");
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

#[test]
fn a_pending_delegation_survives_its_successful_call() {
    let wallet = [set_self_delegate(DELEGATE), vec![STOP]].concat();
    let caller = [call(0xf1, ACCOUNT), vec![POP, STOP]].concat();
    let mut accounts = delegated_account(wallet);
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn a_reverted_call_drops_its_pending_delegation() {
    // `MIDDLE` calls `ACCOUNT`, whose wallet records the delegation, then reverts.
    let middle = [call(0xf1, ACCOUNT), vec![POP], revert_empty()].concat();
    let caller = [call(0xf1, MIDDLE), vec![POP, STOP]].concat();
    let mut accounts = delegated_account(set_self_delegate(DELEGATE));
    accounts.push((MIDDLE, 1, middle.into()));
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

#[test]
fn a_reverted_transaction_drops_every_pending_delegation() {
    let wallet = [set_self_delegate(DELEGATE), vec![STOP]].concat();
    let caller = [call(0xf1, ACCOUNT), vec![POP], revert_empty()].concat();
    let mut accounts = delegated_account(wallet);
    accounts.push((CALLER, 1, caller.into()));
    let (report, mut db) = run_call(&accounts, CALLER);

    assert!(!report.is_success(), "{report:?}");
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

// ==================== ECDSA-disabled accounts ====================

#[test]
fn an_ecdsa_disabled_account_runs_its_delegate_code() {
    let accounts = vec![
        (ACCOUNT, 0, indicator(ECDSA_DISABLED, WALLET)),
        (
            WALLET,
            1,
            [push1(1), sstore_top(0), vec![STOP]].concat().into(),
        ),
    ];
    let (report, db) = run_call(&accounts, ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, ACCOUNT, 0), U256::one());
}

#[test]
fn setselfdelegate_redelegates_an_ecdsa_disabled_account() {
    let accounts = vec![
        (ACCOUNT, 0, indicator(ECDSA_DISABLED, WALLET)),
        (
            WALLET,
            1,
            [set_self_delegate(DELEGATE), vec![STOP]].concat().into(),
        ),
    ];
    let (report, mut db) = run_call(&accounts, ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn an_ecdsa_disabled_account_signs_no_transaction() {
    let wallet: Bytes = vec![STOP].into();
    for (prefix, valid) in [(ECDSA_ENABLED, true), (ECDSA_DISABLED, false)] {
        let accounts = vec![
            (ACCOUNT, 0, indicator(prefix, WALLET)),
            (WALLET, 1, wallet.clone()),
        ];
        let (result, _) = run(Fork::Hegota, ACCOUNT, &accounts, &call_tx(WALLET));
        match result {
            Ok(report) => assert!(valid && report.is_success(), "{report:?}"),
            Err(VMError::TxValidation(error)) => {
                assert!(!valid, "{error:?}");
                assert!(matches!(*error, TxValidationError::SenderNotEOA(_)));
            }
            Err(error) => panic!("unexpected error: {error:?}"),
        }
    }
}

#[test]
fn ecdsa_disabled_code_is_ordinary_code_before_hegota() {
    // `0xef` is an invalid instruction, so running the indicator as code halts.
    let accounts = vec![
        (ACCOUNT, 0, indicator(ECDSA_DISABLED, WALLET)),
        (WALLET, 1, vec![STOP].into()),
        (SENDER, 0, Bytes::new()),
    ];
    let (result, _) = run(Fork::Amsterdam, SENDER, &accounts, &call_tx(ACCOUNT));
    let report = result.expect("the transaction is valid");
    assert!(!report.is_success(), "{report:?}");
    assert_eq!(report.gas_used, GAS_LIMIT);
}

#[test]
fn setselfdelegate_is_an_invalid_instruction_before_hegota() {
    let wallet = [set_self_delegate(DELEGATE), vec![STOP]].concat();
    let mut accounts = delegated_account(wallet);
    accounts.push((SENDER, 0, Bytes::new()));
    let (result, mut db) = run(Fork::Amsterdam, SENDER, &accounts, &call_tx(ACCOUNT));
    let report = result.expect("the transaction is valid");

    assert!(!report.is_success(), "{report:?}");
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

// ==================== EIP-7702 authorizations ====================

fn secret_to_address(secret: &SecretKey) -> Address {
    let public = PublicKey::from_secret_key(SECP256K1, secret).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

fn sign_authorization(address: Address, nonce: u64, secret: &SecretKey) -> AuthorizationTuple {
    let mut message = vec![0x05u8];
    (U256::from(CHAIN_ID), address, nonce).encode(&mut message);
    let digest = SecpMessage::from_digest(keccak(&message).0);
    let (recovery_id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&digest, secret)
        .serialize_compact();
    AuthorizationTuple {
        chain_id: U256::from(CHAIN_ID),
        address,
        nonce,
        y_parity: U256::from(i32::from(recovery_id).unsigned_abs()),
        r_signature: U256::from_big_endian(&signature[..32]),
        s_signature: U256::from_big_endian(&signature[32..]),
    }
}

#[test]
fn an_ecdsa_disabled_authority_authorizes_no_delegation() {
    let secret = SecretKey::from_slice(&[0x11; 32]).unwrap();
    let authority = secret_to_address(&secret);
    for (prefix, applied) in [(ECDSA_ENABLED, true), (ECDSA_DISABLED, false)] {
        let accounts = vec![
            (authority, 0, indicator(prefix, WALLET)),
            (WALLET, 1, vec![STOP].into()),
            (SENDER, 0, Bytes::new()),
        ];
        let tx = Transaction::EIP7702Transaction(EIP7702Transaction {
            chain_id: CHAIN_ID,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: GAS_LIMIT,
            to: WALLET,
            authorization_list: vec![sign_authorization(DELEGATE, 0, &secret)],
            ..Default::default()
        });
        let (result, mut db) = run(Fork::Hegota, SENDER, &accounts, &tx);
        let report = result.expect("the transaction is valid");
        assert!(report.is_success(), "{report:?}");

        let (code, nonce) = if applied {
            (indicator(ECDSA_ENABLED, DELEGATE), 1)
        } else {
            (indicator(ECDSA_DISABLED, WALLET), 0)
        };
        assert_eq!(code_of(&mut db, authority), code);
        assert_eq!(db.get_account(authority).unwrap().info.nonce, nonce);
    }
}

// ==================== EIP-8141 frames ====================

/// A wallet for the frame tests. With no data it approves execution and payment
/// (scope 3); with one word of data it delegates to the address in it; with two
/// words it calls its own account with the first word, so that call delegates,
/// then reverts.
const FRAME_WALLET: &[u8] = &[
    0x36, 0x80, 0x15, 0x60, 0x26, 0x57, // CALLDATASIZE; JUMPI(0x26, CALLDATASIZE == 0)
    0x60, 0x20, 0x14, 0x60, 0x2f, 0x57, // JUMPI(0x2f, CALLDATASIZE == 32)
    0x60, 0x20, 0x60, 0x00, 0x60, 0x00, 0x37, // CALLDATACOPY(0, 0, 32)
    0x60, 0x00, 0x60, 0x00, 0x60, 0x20, 0x60, 0x00, 0x60, 0x00, 0x30, 0x5a,
    0xf1, // CALL(GAS, ADDRESS, 0, 0, 32, 0, 0)
    0x50, 0x60, 0x00, 0x60, 0x00, 0xfd, // POP; REVERT(0, 0)
    0x5b, 0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa, 0x00, // 0x26: APPROVE(0, 0, 3); STOP
    0x5b, 0x60, 0x00, 0x35, 0xa7, // 0x2f: SETSELFDELEGATE(CALLDATALOAD(0))
];

/// The target [`frame`] gives a frame: a stand-in for the sender of the
/// transaction the frame runs in, which [`run_frames`] and [`run_owner_frames`]
/// replace with that sender.
const TX_SENDER: Address = Address::repeat_byte(0xEE);

/// `frames` with every target [`TX_SENDER`] replaced by `sender`.
fn at_sender(mut frames: Vec<Frame>, sender: Address) -> Vec<Frame> {
    for frame in &mut frames {
        if frame.target == TX_SENDER {
            frame.target = sender;
        }
    }
    frames
}

fn frame(mode: FrameMode, flags: u8, data: Vec<u8>) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target: TX_SENDER,
        gas_limit: 200_000,
        state_gas_limit: 1_000_000,
        value: U256::zero(),
        data: data.into(),
    }
}

fn word(address: Address) -> Vec<u8> {
    H256::from(address).as_bytes().to_vec()
}

/// Runs a frame transaction of `ACCOUNT`, which delegates to `FRAME_WALLET`,
/// whose first frame approves and whose other frames are `frames`. `DELEGATE`
/// stores the prefix of its account's code at slot 1, and `REVERTER` reverts.
fn run_frames(frames: Vec<Frame>) -> GeneralizedDatabase {
    let mut all = vec![frame(FrameMode::Verify, 0x03, Vec::new())];
    all.extend(frames);
    let tx = FrameTransaction {
        chain_id: U256::from(CHAIN_ID),
        nonce_keys: vec![],
        nonce: 0,
        sender: ACCOUNT,
        frames: at_sender(all, ACCOUNT),
        max_fee: U256::from(10u64).pow(18.into()),
        max_priority_fee_per_gas: U256::one(),
        blob_versioned_hashes: Vec::new(),
        inner_hash: Default::default(),
        cached_canonical: Default::default(),
    };
    let accounts = vec![
        (ACCOUNT, 0, indicator(ECDSA_ENABLED, WALLET)),
        (WALLET, 1, FRAME_WALLET.to_vec().into()),
        (
            DELEGATE,
            1,
            [store_own_code_prefix(1), vec![STOP]].concat().into(),
        ),
        (REVERTER, 1, revert_empty().into()),
    ];
    let mut environment = env(Fork::Hegota, ACCOUNT, tx.max_gas());
    environment.gas_price = tx
        .fee_budget(environment.base_fee_per_gas, U256::zero())
        .expect("the fee budget covers the base fee")
        .gas_price;
    let tx = Transaction::FrameTransaction(tx);
    let mut db = seeded_db(&accounts);
    {
        let mut vm = VM::new(
            environment,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("VM::new");
        vm.execute().expect("the frame transaction is valid");
    }
    db
}

#[test]
fn a_frame_writes_its_pending_delegation_when_it_ends() {
    // The third frame runs the new delegate, which sees the ECDSA-disabled indicator.
    let mut db = run_frames(vec![
        frame(FrameMode::Sender, 0, word(DELEGATE)),
        frame(FrameMode::Sender, 0, vec![1]),
    ]);

    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
    assert_eq!(storage_slot(&db, ACCOUNT, 1), U256::from(0xef0101));
}

#[test]
fn a_failed_frame_drops_its_pending_delegation() {
    let mut db = run_frames(vec![frame(
        FrameMode::Sender,
        0,
        [word(DELEGATE), vec![0; 32]].concat(),
    )]);

    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

#[test]
fn a_failed_atomic_batch_undoes_a_delegation_an_earlier_frame_wrote() {
    let atomic_batch = ATOMIC_BATCH_FLAG;
    let failing = Frame {
        target: REVERTER,
        ..frame(FrameMode::Sender, 0, Vec::new())
    };
    let mut db = run_frames(vec![
        frame(FrameMode::Sender, atomic_batch, word(DELEGATE)),
        failing,
    ]);

    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

// ==================== EIP-8141 set-delegate operation ====================

/// `STATE_BYTES_PER_AUTH_BASE * CPSB` and `STATE_BYTES_PER_NEW_ACCOUNT * CPSB`.
const AUTH_BASE_STATE_GAS: u64 = 23 * 1530;
const NEW_ACCOUNT_STATE_GAS: u64 = 120 * 1530;
/// The operation's execution cost at a warm sender: the frame's access charge and
/// `SETSELFDELEGATE_WRITE_GAS`.
const SET_DELEGATE_GAS: u64 = ACCESS_GAS + WRITE_GAS;

fn owner_key() -> SecretKey {
    SecretKey::from_slice(&[0x22; 32]).unwrap()
}

fn sponsor_key() -> SecretKey {
    SecretKey::from_slice(&[0x33; 32]).unwrap()
}

fn set_delegate_data(delegate: Address) -> Vec<u8> {
    [&[SET_DELEGATE_SELECTOR][..], delegate.as_bytes()].concat()
}

/// A proof frame claiming `signer`'s secp256k1 signature over the signature hash,
/// with a placeholder signature that `sign_proofs` fills in.
fn secp256k1_proof_frame(signer: Address) -> Frame {
    Frame {
        mode: u8::from(FrameMode::Proof),
        flags: 0,
        target: FRAME_TX_SECP256K1_VERIFIER,
        gas_limit: SECP256K1_VERIFIER_GAS + 100,
        state_gas_limit: 0,
        value: U256::zero(),
        data: [&[32u8, 32][..], &word(signer), &[0; 32], &[0; 65]]
            .concat()
            .into(),
    }
}

/// Fills in each proof frame's signature, made with the key of the account its
/// claim names among `keys`, over the transaction's signature hash.
fn sign_proofs(tx: &mut FrameTransaction, keys: &[SecretKey]) {
    let digest = SecpMessage::from_digest(tx.compute_sig_hash().unwrap().0);
    for frame in tx.frames.iter_mut().filter(|frame| frame.is_proof()) {
        let key = keys
            .iter()
            .find(|key| H256::from(secret_to_address(key)).as_bytes() == &frame.data[2..34])
            .expect("a key for the claim");
        let (recovery_id, signature) = SECP256K1
            .sign_ecdsa_recoverable(&digest, key)
            .serialize_compact();
        let mut data = frame.data[..66].to_vec();
        data.push(u8::try_from(i32::from(recovery_id)).unwrap());
        data.extend_from_slice(&signature);
        frame.data = data.into();
    }
    tx.inner_hash = Default::default();
    tx.cached_canonical = Default::default();
}

/// Runs a frame transaction of the account of `owner_key()`, an account without
/// code that exists only when `owner_exists`, made of `frames` with their proofs
/// signed by the owner and the sponsor of `sponsor_key()`, which holds a balance.
/// `DELEGATE` stores the prefix of its account's code at slot 1, `WALLET` runs
/// `SETSELFDELEGATE` of the address in its data, and `REVERTER` reverts.
fn run_owner_frames(
    owner_exists: bool,
    frames: Vec<Frame>,
) -> (Result<ExecutionReport, VMError>, GeneralizedDatabase) {
    let owner = secret_to_address(&owner_key());
    let mut tx = FrameTransaction {
        chain_id: U256::from(CHAIN_ID),
        nonce_keys: vec![],
        nonce: 0,
        sender: owner,
        frames: at_sender(frames, owner),
        max_fee: U256::from(10u64).pow(17.into()),
        max_priority_fee_per_gas: U256::one(),
        blob_versioned_hashes: Vec::new(),
        inner_hash: Default::default(),
        cached_canonical: Default::default(),
    };
    sign_proofs(&mut tx, &[owner_key(), sponsor_key()]);
    let mut accounts = vec![
        (secret_to_address(&sponsor_key()), 0, Bytes::new()),
        (
            DELEGATE,
            1,
            [store_own_code_prefix(1), vec![STOP]].concat().into(),
        ),
        (WALLET, 1, set_self_delegate_from_calldata().into()),
        (REVERTER, 1, revert_empty().into()),
    ];
    if owner_exists {
        accounts.push((owner, 0, Bytes::new()));
    }
    let mut environment = env(Fork::Hegota, owner, tx.max_gas());
    environment.gas_price = tx
        .fee_budget(environment.base_fee_per_gas, U256::zero())
        .expect("the fee budget covers the base fee")
        .gas_price;
    let tx = Transaction::FrameTransaction(tx);
    let mut db = seeded_db(&accounts);
    let result = {
        let mut vm = VM::new(
            environment,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("VM::new");
        vm.execute()
    };
    (result, db)
}

/// A proof of the owner's signature and the default code's approval of execution
/// and payment, then `frames`.
fn self_approved(frames: Vec<Frame>) -> Vec<Frame> {
    let owner = secret_to_address(&owner_key());
    let mut all = vec![
        secp256k1_proof_frame(owner),
        frame(
            FrameMode::Verify,
            APPROVE_EXECUTION | APPROVE_PAYMENT,
            Vec::new(),
        ),
    ];
    all.extend(frames);
    all
}

fn frame_results(report: &ExecutionReport) -> &[ethrex_levm::errors::FrameResult] {
    report
        .frame_results
        .as_deref()
        .expect("a frame transaction")
}

#[test]
fn default_code_selectors_are_one_byte_indices() {
    // The data of the default code's operations is not ABI-encoded: a one-byte,
    // zero-based selector, then the operation's fields.
    assert_eq!(
        (SET_DELEGATE_SELECTOR, SET_KEY_SELECTOR, VOUCH_SELECTOR),
        (0x00, 0x01, 0x02)
    );
    assert_eq!(SET_DELEGATE_DATA_LENGTH, 1 + 20);
    assert_eq!((SET_KEY_DATA_MIN_LENGTH, SET_KEY_DATA_MAX_LENGTH), (53, 85));
    assert_eq!(VOUCH_DATA_LENGTH, 1 + 32 + 32);
    assert_eq!(set_delegate_data(DELEGATE).len(), SET_DELEGATE_DATA_LENGTH);
}

#[test]
fn set_delegate_gives_an_account_without_code_its_first_delegation() {
    // The frame after the operation, in its atomic batch, runs the new delegate,
    // which sees the ECDSA-disabled indicator.
    let (result, mut db) = run_owner_frames(
        true,
        self_approved(vec![
            frame(
                FrameMode::Sender,
                ATOMIC_BATCH_FLAG,
                set_delegate_data(DELEGATE),
            ),
            frame(FrameMode::Sender, 0, Vec::new()),
        ]),
    );
    let report = result.expect("the frame transaction is valid");
    let owner = secret_to_address(&owner_key());

    assert_eq!(
        frame_results(&report)[2],
        (
            FRAME_RECEIPT_STATUS_SUCCESS,
            SET_DELEGATE_GAS,
            AUTH_BASE_STATE_GAS,
            Vec::new()
        )
    );
    assert_eq!(frame_results(&report)[3].0, FRAME_RECEIPT_STATUS_SUCCESS);
    assert_eq!(code_of(&mut db, owner), indicator(ECDSA_DISABLED, DELEGATE));
    assert_eq!(storage_slot(&db, owner, 1), U256::from(0xef0101));
}

#[test]
fn a_failed_atomic_batch_undoes_the_set_delegate_write() {
    let failing = Frame {
        target: REVERTER,
        ..frame(FrameMode::Sender, 0, Vec::new())
    };
    let (result, mut db) = run_owner_frames(
        true,
        self_approved(vec![
            frame(
                FrameMode::Sender,
                ATOMIC_BATCH_FLAG,
                set_delegate_data(DELEGATE),
            ),
            failing,
        ]),
    );
    let report = result.expect("the frame transaction is valid");
    let owner = secret_to_address(&owner_key());

    // The unrolled frame keeps its status and execution gas, with no state gas.
    assert_eq!(
        frame_results(&report)[2],
        (
            FRAME_RECEIPT_STATUS_SUCCESS,
            SET_DELEGATE_GAS,
            0,
            Vec::new()
        )
    );
    assert_eq!(frame_results(&report)[3].0, FRAME_RECEIPT_STATUS_FAILURE);
    assert!(code_of(&mut db, owner).is_empty());
}

#[test]
fn set_delegate_reverts_for_anything_but_the_selector_and_a_non_zero_address() {
    let full = set_delegate_data(DELEGATE);
    let malformed = [
        (
            "one byte short",
            full[..SET_DELEGATE_DATA_LENGTH - 1].to_vec(),
        ),
        ("one byte long", [full.clone(), vec![0]].concat()),
        ("the selector alone", vec![SET_DELEGATE_SELECTOR]),
        (
            "ABI-encoded",
            [&[SET_DELEGATE_SELECTOR][..], &word(DELEGATE)].concat(),
        ),
        ("the zero address", set_delegate_data(Address::zero())),
    ];
    for (shape, data) in malformed {
        // The next frame in the batch is skipped once the operation fails.
        let (result, mut db) = run_owner_frames(
            true,
            self_approved(vec![
                frame(FrameMode::Sender, ATOMIC_BATCH_FLAG, data),
                frame(FrameMode::Sender, 0, Vec::new()),
            ]),
        );
        let report = result.expect("the frame transaction is valid");

        assert_eq!(
            frame_results(&report)[2],
            (FRAME_RECEIPT_STATUS_FAILURE, ACCESS_GAS, 0, Vec::new()),
            "{shape}"
        );
        assert_eq!(
            frame_results(&report)[3].0,
            FRAME_RECEIPT_STATUS_SKIPPED,
            "{shape}"
        );
        assert!(
            code_of(&mut db, secret_to_address(&owner_key())).is_empty(),
            "{shape}"
        );
    }
}

#[test]
fn set_delegate_halts_when_a_pool_cannot_cover_its_charge() {
    let operation = |gas_limit: u64, state_gas_limit: u64| Frame {
        gas_limit,
        state_gas_limit,
        ..frame(FrameMode::Sender, 0, set_delegate_data(DELEGATE))
    };
    let cases = [
        (
            "exact",
            operation(SET_DELEGATE_GAS, AUTH_BASE_STATE_GAS),
            true,
        ),
        (
            "execution gas short",
            operation(SET_DELEGATE_GAS - 1, AUTH_BASE_STATE_GAS),
            false,
        ),
        (
            "state gas short",
            operation(SET_DELEGATE_GAS, AUTH_BASE_STATE_GAS - 1),
            false,
        ),
    ];
    for (case, operation, succeeds) in cases {
        let budget = operation.gas_limit;
        let (result, mut db) = run_owner_frames(true, self_approved(vec![operation]));
        let report = result.expect("the frame transaction is valid");
        let code = code_of(&mut db, secret_to_address(&owner_key()));

        if succeeds {
            assert_eq!(
                frame_results(&report)[2],
                (
                    FRAME_RECEIPT_STATUS_SUCCESS,
                    SET_DELEGATE_GAS,
                    AUTH_BASE_STATE_GAS,
                    Vec::new()
                ),
                "{case}"
            );
            assert_eq!(code, indicator(ECDSA_DISABLED, DELEGATE), "{case}");
        } else {
            // An exceptional halt consumes the frame's execution budget.
            assert_eq!(
                frame_results(&report)[2],
                (FRAME_RECEIPT_STATUS_FAILURE, budget, 0, Vec::new()),
                "{case}"
            );
            assert!(code.is_empty(), "{case}");
        }
    }
}

#[test]
fn set_delegate_pays_for_a_sender_that_does_not_exist_yet() {
    // Payment is approved by the sponsor after the operation, so the owner does not
    // exist when the operation runs. The operation pays for creating it, and the
    // later approval, whose nonce increment would have created it, pays nothing.
    // When the operation halts, the approval pays for the creation instead.
    let owner = secret_to_address(&owner_key());
    let sponsor = secret_to_address(&sponsor_key());
    let state_gas = NEW_ACCOUNT_STATE_GAS + AUTH_BASE_STATE_GAS;
    for (state_gas_limit, succeeds) in [(state_gas, true), (state_gas - 1, false)] {
        let pay = Frame {
            target: sponsor,
            state_gas_limit: NEW_ACCOUNT_STATE_GAS,
            ..frame(FrameMode::Verify, APPROVE_PAYMENT, Vec::new())
        };
        let frames = vec![
            secp256k1_proof_frame(owner),
            secp256k1_proof_frame(sponsor),
            frame(FrameMode::Verify, APPROVE_EXECUTION, Vec::new()),
            Frame {
                state_gas_limit,
                ..frame(FrameMode::Sender, 0, set_delegate_data(DELEGATE))
            },
            pay,
        ];
        let (result, mut db) = run_owner_frames(false, frames);
        let report = result.expect("the frame transaction is valid");
        let results = frame_results(&report);

        if succeeds {
            assert_eq!(
                results[3],
                (
                    FRAME_RECEIPT_STATUS_SUCCESS,
                    SET_DELEGATE_GAS,
                    state_gas,
                    Vec::new()
                )
            );
            assert_eq!(results[4].0, FRAME_RECEIPT_STATUS_SUCCESS);
            assert_eq!(results[4].2, 0, "the approval creates no account");
            assert_eq!(code_of(&mut db, owner), indicator(ECDSA_DISABLED, DELEGATE));
        } else {
            assert_eq!(
                results[3],
                (FRAME_RECEIPT_STATUS_FAILURE, 200_000, 0, Vec::new())
            );
            assert_eq!(results[4].2, NEW_ACCOUNT_STATE_GAS);
            assert!(code_of(&mut db, owner).is_empty());
        }
        assert_eq!(db.get_account(owner).unwrap().info.nonce, 1);
    }
}

#[test]
fn other_frames_at_an_account_without_code_call_empty_code() {
    let owner = secret_to_address(&owner_key());
    let mut other_selector = set_delegate_data(DELEGATE);
    other_selector[0] = VOUCH_SELECTOR + 1;
    // The four-byte ABI selector of `setDelegate(address)` starts with 0xca, which
    // selects no operation.
    let abi_selector = [
        &keccak(b"setDelegate(address)").as_bytes()[..4],
        DELEGATE.as_bytes(),
    ]
    .concat();
    let cases = [
        (
            "the first byte past the selectors",
            frame(FrameMode::Sender, 0, other_selector),
        ),
        (
            "a first byte of 0xff",
            frame(FrameMode::Sender, 0, vec![0xff; SET_DELEGATE_DATA_LENGTH]),
        ),
        ("an ABI selector", frame(FrameMode::Sender, 0, abi_selector)),
        ("empty data", frame(FrameMode::Sender, 0, Vec::new())),
        (
            "a default frame",
            Frame {
                target: owner,
                ..frame(FrameMode::Default, 0, set_delegate_data(DELEGATE))
            },
        ),
        (
            "another account",
            Frame {
                target: Address::repeat_byte(0x7e),
                ..frame(FrameMode::Sender, 0, set_delegate_data(DELEGATE))
            },
        ),
    ];
    for (case, other) in cases {
        let (result, mut db) = run_owner_frames(true, self_approved(vec![other]));
        let report = result.expect("the frame transaction is valid");
        let (status, _, state_gas, logs) = &frame_results(&report)[2];

        assert_eq!(*status, FRAME_RECEIPT_STATUS_SUCCESS, "{case}");
        assert_eq!(*state_gas, 0, "{case}");
        assert!(logs.is_empty(), "{case}");
        assert!(code_of(&mut db, owner).is_empty(), "{case}");
    }
}

#[test]
fn set_delegate_checks_the_value_before_the_operation() {
    let owner = secret_to_address(&owner_key());
    // The owner, also the payer, holds 10^18 less the escrow.
    let operation = |value: U256| Frame {
        value,
        ..frame(FrameMode::Sender, 0, set_delegate_data(DELEGATE))
    };

    let (result, mut db) = run_owner_frames(
        true,
        self_approved(vec![operation(U256::from(10u64).pow(18.into()))]),
    );
    let report = result.expect("the frame transaction is valid");
    assert_eq!(
        frame_results(&report)[2],
        (FRAME_RECEIPT_STATUS_FAILURE, ACCESS_GAS, 0, Vec::new())
    );
    assert!(code_of(&mut db, owner).is_empty());

    // A value the owner covers goes to itself: no transfer log and no charge.
    let (result, mut db) = run_owner_frames(true, self_approved(vec![operation(U256::one())]));
    let report = result.expect("the frame transaction is valid");
    assert_eq!(
        frame_results(&report)[2],
        (
            FRAME_RECEIPT_STATUS_SUCCESS,
            SET_DELEGATE_GAS,
            AUTH_BASE_STATE_GAS,
            Vec::new()
        )
    );
    assert_eq!(code_of(&mut db, owner), indicator(ECDSA_DISABLED, DELEGATE));
}

#[test]
fn a_later_setselfdelegate_compares_with_the_indicator_set_delegate_wrote() {
    // After the operation delegates to `WALLET`, the next frame calls the owner,
    // whose `WALLET` code runs `SETSELFDELEGATE` of the address in its data.
    let next_frame_gas = |delegate: Address| {
        let (result, mut db) = run_owner_frames(
            true,
            self_approved(vec![
                frame(FrameMode::Sender, 0, set_delegate_data(WALLET)),
                frame(FrameMode::Sender, 0, word(delegate)),
            ]),
        );
        let report = result.expect("the frame transaction is valid");
        let (status, gas, _, _) = frame_results(&report)[3].clone();
        assert_eq!(status, FRAME_RECEIPT_STATUS_SUCCESS);
        (gas, code_of(&mut db, secret_to_address(&owner_key())))
    };

    let (same, code) = next_frame_gas(WALLET);
    assert_eq!(code, indicator(ECDSA_DISABLED, WALLET));
    let (other, code) = next_frame_gas(DELEGATE);
    assert_eq!(code, indicator(ECDSA_DISABLED, DELEGATE));
    assert_eq!(other - same, WRITE_GAS);
}
