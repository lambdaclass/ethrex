//! EIP-7851: Code-Controlled EOA Delegation
//!
//! `SETSELFDELEGATE` (0xa7) records `0xef0101 || delegate` as the pending code of
//! the executing account. The pending code is written when the top-level frame
//! (of a transaction, or of each EIP-8141 frame) ends without reverting or
//! halting. `0xef0101 || delegate` executes like an EIP-7702 designation, but the
//! account's ECDSA key no longer signs transactions or authorizations.

use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    Account, AuthorizationTuple, BlockHeader, Code, EIP1559Transaction, EIP7702Transaction, Fork,
    Frame, FrameMode, FrameTransaction, Transaction, TxKind,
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

const SETSELFDELEGATE: u8 = 0xa7;
const STOP: u8 = 0x00;
const POP: u8 = 0x50;
const SSTORE: u8 = 0x55;
const REVERT: u8 = 0xfd;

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

/// `SETSELFDELEGATE(delegate)`, leaving its result on the stack.
fn set_self_delegate(delegate: Address) -> Vec<u8> {
    [push20(delegate), vec![SETSELFDELEGATE]].concat()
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
    [
        // EXTCODECOPY(ADDRESS, 0, 0, 3)
        push1(3),
        push1(0),
        push1(0),
        vec![0x30, 0x3c],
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

#[test]
fn setselfdelegate_disables_ecdsa_when_the_transaction_ends() {
    let wallet = [set_self_delegate(DELEGATE), sstore_top(0), vec![STOP]].concat();
    let (report, mut db) = run_call(&delegated_account(wallet), ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, ACCOUNT, 0), U256::one());
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn setselfdelegate_costs_9500_gas() {
    // GAS; SETSELFDELEGATE(DELEGATE); POP; GAS; SWAP1; SUB -> 3 + 9500 + 2 + 2.
    let wallet = [
        vec![0x5a],
        set_self_delegate(DELEGATE),
        vec![POP, 0x5a, 0x90, 0x03],
        sstore_top(0),
        vec![STOP],
    ]
    .concat();
    let (report, db) = run_call(&delegated_account(wallet), ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, ACCOUNT, 0), U256::from(9_507));
}

#[test]
fn setselfdelegate_leaves_the_code_unchanged_until_the_transaction_ends() {
    let wallet = [
        set_self_delegate(DELEGATE),
        vec![POP],
        store_own_code_prefix(0),
        vec![STOP],
    ]
    .concat();
    let (report, mut db) = run_call(&delegated_account(wallet), ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, ACCOUNT, 0), U256::from(0xef0100));
    assert_eq!(
        code_of(&mut db, ACCOUNT),
        indicator(ECDSA_DISABLED, DELEGATE)
    );
}

#[test]
fn setselfdelegate_to_the_zero_address_pushes_zero_and_changes_nothing() {
    // Stores the result plus one, to tell a pushed 0 from an untouched slot.
    let wallet = [
        set_self_delegate(Address::zero()),
        push1(1),
        vec![0x01],
        sstore_top(0),
        vec![STOP],
    ]
    .concat();
    let (report, mut db) = run_call(&delegated_account(wallet), ACCOUNT);

    assert!(report.is_success(), "{report:?}");
    assert_eq!(storage_slot(&db, ACCOUNT, 0), U256::one());
    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}

#[test]
fn the_last_setselfdelegate_of_a_transaction_wins() {
    let wallet = [
        set_self_delegate(DELEGATE),
        vec![POP],
        set_self_delegate(OTHER_DELEGATE),
        vec![STOP],
    ]
    .concat();
    let (report, mut db) = run_call(&delegated_account(wallet), ACCOUNT);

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
    let wallet = [set_self_delegate(DELEGATE), revert_empty()].concat();
    let caller = [call(0xf1, ACCOUNT), vec![POP, STOP]].concat();
    let mut accounts = delegated_account(wallet);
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
/// (scope 3); otherwise it delegates to the address in its first data word and,
/// with exactly two words of data, reverts.
const FRAME_WALLET: &[u8] = &[
    0x36, 0x60, 0x0c, 0x57, // CALLDATASIZE; JUMPI(12)
    0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa, 0x00, // APPROVE(0, 0, 3); STOP
    0x5b, 0x60, 0x00, 0x35, 0xa7, 0x50, // 12: SETSELFDELEGATE(CALLDATALOAD(0)); POP
    0x60, 0x40, 0x36, 0x14, 0x60, 0x1a, 0x57, 0x00, // JUMPI(26, CALLDATASIZE == 64); STOP
    0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd, // 26: REVERT(0, 0)
];

fn frame(mode: FrameMode, flags: u8, data: Vec<u8>) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target: None,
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
        chain_id: CHAIN_ID,
        nonce_keys: vec![],
        nonce: 0,
        sender: ACCOUNT,
        frames: all,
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
    let atomic_batch = ethrex_common::types::ATOMIC_BATCH_FLAG;
    let failing = Frame {
        target: Some(REVERTER),
        ..frame(FrameMode::Sender, 0, Vec::new())
    };
    let mut db = run_frames(vec![
        frame(FrameMode::Sender, atomic_batch, word(DELEGATE)),
        failing,
    ]);

    assert_eq!(code_of(&mut db, ACCOUNT), indicator(ECDSA_ENABLED, WALLET));
}
