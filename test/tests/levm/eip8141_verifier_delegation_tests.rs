//! EIP-8141 protocol verifiers that hold code in state.
//!
//! A protocol verifier is an address, not an account: a message call to it halts,
//! and a call that reaches it through a delegation (`0xef0100` or `0xef0101`) is not
//! a call to it and executes nothing. Neither runs the code its address holds. The
//! delegation is still paid for and recorded: the verifier is charged and warmed as
//! the delegate, and appears in the block access list.

use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    Account, BlockHeader, Code, EIP1559Transaction, FRAME_RECEIPT_STATUS_FAILURE,
    FRAME_RECEIPT_STATUS_SUCCESS, FRAME_TX_SECP256K1_VERIFIER, Fork, Frame, FrameMode,
    FrameTransaction, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256, constants::EMPTY_TRIE_HASH};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::environment::{EVMConfig, Environment};
use ethrex_levm::errors::ExecutionReport;
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_storage::Store;
use ethrex_vm::DynVmDatabase;
use rustc_hash::FxHashMap;
use std::sync::Arc;

const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 1_000_000;

const VERIFIER: Address = FRAME_TX_SECP256K1_VERIFIER;
const SENDER: Address = Address::repeat_byte(0x10);
/// An account whose code is a delegation indicator.
const ACCOUNT: Address = Address::repeat_byte(0x20);
/// A contract that calls `ACCOUNT` or `VERIFIER`.
const CALLER: Address = Address::repeat_byte(0x30);
/// An ordinary delegate without code, to compare charges with.
const EMPTY_DELEGATE: Address = Address::repeat_byte(0x40);
/// The sender of the frame transactions, which approves both scopes.
const FRAME_SENDER: Address = Address::repeat_byte(0x50);

const ECDSA_ENABLED: [u8; 3] = [0xef, 0x01, 0x00];
const ECDSA_DISABLED: [u8; 3] = [0xef, 0x01, 0x01];

const CALL: u8 = 0xf1;
const DELEGATECALL: u8 = 0xf4;
const STATICCALL: u8 = 0xfa;

/// Code stored at the verifier's address, which must never run: it writes slot 0
/// of the account it runs for and returns a word.
const VERIFIER_CODE: &[u8] = &[
    0x60, 0x01, 0x60, 0x00, 0x55, // SSTORE(0, 1)
    0x60, 0x2a, 0x60, 0x00, 0x52, // MSTORE(0, 42)
    0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
];

/// `APPROVE(0, 0, 3)`: the frame sender approves execution and payment.
const APPROVE_BOTH_CODE: &[u8] = &[0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa];

// ==================== Bytecode helpers ====================

fn indicator(prefix: [u8; 3], target: Address) -> Bytes {
    [&prefix[..], target.as_bytes()].concat().into()
}

/// Calls `target` twice with `opcode`, 100,000 gas and no data, storing for call `i`
/// its result at slot `10 + 2i` and its `RETURNDATASIZE` at slot `11 + 2i`. The
/// second call finds the delegate warm.
fn caller_code(opcode: u8, target: Address) -> Bytes {
    let mut code = Vec::new();
    for slot in [10u8, 12] {
        code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00]);
        if opcode == CALL {
            code.extend_from_slice(&[0x60, 0x00]);
        }
        code.push(0x73);
        code.extend_from_slice(target.as_bytes());
        code.extend_from_slice(&[0x62, 0x01, 0x86, 0xa0, opcode]);
        code.extend_from_slice(&[0x60, slot, 0x55]); // SSTORE(slot, result)
        code.extend_from_slice(&[0x3d, 0x60, slot + 1, 0x55]); // SSTORE(slot + 1, RETURNDATASIZE)
    }
    code.push(0x00);
    code.into()
}

// ==================== Harness ====================

type SeededAccount = (Address, Bytes);

fn seeded_db(accounts: &[SeededAccount]) -> GeneralizedDatabase {
    let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
    let header = BlockHeader {
        state_root: *EMPTY_TRIE_HASH,
        ..Default::default()
    };
    let store: DynVmDatabase = Box::new(StoreVmDatabase::new(store, header).unwrap());
    let mut cache: FxHashMap<Address, Account> = FxHashMap::default();
    for (address, code) in accounts {
        cache.insert(
            *address,
            Account::new(
                U256::from(10u64).pow(18.into()),
                Code::from_bytecode(code.clone(), &NativeCrypto),
                u64::from(!code.is_empty()),
                FxHashMap::default(),
            ),
        );
    }
    let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(store), cache);
    db.enable_bal_recording();
    db.set_bal_index(1);
    db
}

fn env(origin: Address, gas_limit: u64) -> Environment {
    Environment {
        origin,
        gas_limit,
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        chain_id: U256::from(CHAIN_ID),
        base_fee_per_gas: U256::from(1),
        gas_price: U256::from(1),
        tx_max_fee_per_gas: Some(U256::from(1)),
        block_gas_limit: 30_000_000,
        ..Default::default()
    }
}

struct Run {
    report: ExecutionReport,
    db: GeneralizedDatabase,
}

impl Run {
    fn execute(mut db: GeneralizedDatabase, env: Environment, tx: &Transaction) -> Self {
        let report = {
            let mut vm = VM::new(
                env,
                &mut db,
                tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .expect("VM::new");
            vm.execute().expect("the transaction is valid")
        };
        Run { report, db }
    }

    /// A call from `SENDER` to `to`, with `accounts` in state.
    fn call(accounts: &[SeededAccount], to: Address) -> Self {
        let mut seeded = accounts.to_vec();
        seeded.push((SENDER, Bytes::new()));
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: CHAIN_ID,
            max_fee_per_gas: 1,
            gas_limit: GAS_LIMIT,
            to: TxKind::Call(to),
            ..Default::default()
        });
        Self::execute(seeded_db(&seeded), env(SENDER, GAS_LIMIT), &tx)
    }

    /// A frame transaction of `FRAME_SENDER` whose second frame is a `SENDER`
    /// frame targeting `target`.
    fn frame(accounts: &[SeededAccount], target: Address) -> Self {
        let mut seeded = accounts.to_vec();
        seeded.push((FRAME_SENDER, Bytes::from_static(APPROVE_BOTH_CODE)));
        let frame = |mode: FrameMode, flags: u8, target: Address| Frame {
            mode: u8::from(mode),
            flags,
            target: Some(target),
            gas_limit: 200_000,
            state_gas_limit: 1_000_000,
            value: U256::zero(),
            data: Bytes::new(),
        };
        let tx = FrameTransaction {
            chain_id: CHAIN_ID,
            nonce_keys: vec![],
            // `seeded_db` gives an account with code nonce 1.
            nonce: 1,
            sender: FRAME_SENDER,
            frames: vec![
                frame(FrameMode::Verify, 0x03, FRAME_SENDER),
                frame(FrameMode::Sender, 0, target),
            ],
            max_fee: U256::from(10u64).pow(18.into()),
            max_priority_fee_per_gas: U256::one(),
            blob_versioned_hashes: Vec::new(),
            inner_hash: Default::default(),
            cached_canonical: Default::default(),
        };
        let mut environment = env(FRAME_SENDER, tx.max_gas());
        environment.tx_nonce = tx.nonce;
        environment.gas_price = tx
            .fee_budget(environment.base_fee_per_gas, U256::zero())
            .expect("the fee budget covers the base fee")
            .gas_price;
        let tx = Transaction::FrameTransaction(tx);
        Self::execute(seeded_db(&seeded), environment, &tx)
    }

    fn slot(&self, address: Address, slot: u8) -> U256 {
        self.db
            .current_accounts_state
            .get(&address)
            .and_then(|account| account.storage.get(&H256::from_low_u64_be(slot.into())))
            .copied()
            .unwrap_or_default()
    }

    /// The status of the frame at `index`.
    fn frame_status(&self, index: usize) -> u8 {
        self.report
            .frame_results
            .as_ref()
            .expect("a frame transaction")[index]
            .0
    }

    fn in_bal(&mut self, address: Address) -> bool {
        self.db
            .take_bal()
            .expect("BAL recording was enabled")
            .accounts()
            .iter()
            .any(|account| account.address == address)
    }
}

/// The verifier holding `VERIFIER_CODE`, and `ACCOUNT` delegating to `delegate`.
fn delegation_to(prefix: [u8; 3], delegate: Address) -> Vec<SeededAccount> {
    vec![
        (VERIFIER, Bytes::from_static(VERIFIER_CODE)),
        (ACCOUNT, indicator(prefix, delegate)),
    ]
}

// ==================== Calls to the verifier itself ====================

#[test]
fn a_message_call_to_a_verifier_holding_code_halts_without_running_it() {
    for opcode in [CALL, DELEGATECALL, STATICCALL] {
        let accounts = vec![
            (VERIFIER, Bytes::from_static(VERIFIER_CODE)),
            (CALLER, caller_code(opcode, VERIFIER)),
        ];
        let run = Run::call(&accounts, CALLER);

        assert!(run.report.is_success(), "{opcode:#x}: {:?}", run.report);
        assert_eq!(
            run.slot(CALLER, 10),
            U256::zero(),
            "{opcode:#x}: the call fails"
        );
        assert_eq!(
            run.slot(CALLER, 11),
            U256::zero(),
            "{opcode:#x}: no return data"
        );
        assert_eq!(
            run.slot(CALLER, 0),
            U256::zero(),
            "{opcode:#x}: its code never ran"
        );
        assert_eq!(
            run.slot(VERIFIER, 0),
            U256::zero(),
            "{opcode:#x}: its code never ran"
        );
    }
}

#[test]
fn a_transaction_to_a_verifier_holding_code_halts_without_running_it() {
    let run = Run::call(&[(VERIFIER, Bytes::from_static(VERIFIER_CODE))], VERIFIER);

    assert!(!run.report.is_success(), "{:?}", run.report);
    assert_eq!(
        run.report.gas_used, GAS_LIMIT,
        "an exceptional halt uses all gas"
    );
    assert_eq!(run.slot(VERIFIER, 0), U256::zero());
}

#[test]
fn a_frame_targeting_a_verifier_holding_code_fails_without_running_it() {
    let run = Run::frame(&[(VERIFIER, Bytes::from_static(VERIFIER_CODE))], VERIFIER);

    assert_eq!(run.frame_status(1), FRAME_RECEIPT_STATUS_FAILURE);
    assert_eq!(run.slot(VERIFIER, 0), U256::zero());
}

// ==================== Calls through a delegation to the verifier ====================

#[test]
fn a_message_call_through_a_delegation_to_a_verifier_runs_nothing() {
    for prefix in [ECDSA_ENABLED, ECDSA_DISABLED] {
        for opcode in [CALL, DELEGATECALL, STATICCALL] {
            let mut accounts = delegation_to(prefix, VERIFIER);
            accounts.push((CALLER, caller_code(opcode, ACCOUNT)));
            let mut run = Run::call(&accounts, CALLER);

            assert!(run.report.is_success(), "{opcode:#x}: {:?}", run.report);
            for slot in [10, 12] {
                assert_eq!(run.slot(CALLER, slot), U256::one(), "{opcode:#x}: succeeds");
                assert_eq!(
                    run.slot(CALLER, slot + 1),
                    U256::zero(),
                    "{opcode:#x}: returns nothing"
                );
            }
            assert_eq!(
                run.slot(ACCOUNT, 0),
                U256::zero(),
                "{opcode:#x}: no code ran"
            );
            assert_eq!(
                run.slot(CALLER, 0),
                U256::zero(),
                "{opcode:#x}: no code ran"
            );
            assert!(
                run.in_bal(VERIFIER),
                "{opcode:#x}: the delegate is recorded"
            );

            // The delegation is charged, cold then warm, as one to any other delegate.
            let mut accounts = delegation_to(prefix, EMPTY_DELEGATE);
            accounts.push((CALLER, caller_code(opcode, ACCOUNT)));
            let reference = Run::call(&accounts, CALLER);
            assert_eq!(
                run.report.gas_used, reference.report.gas_used,
                "{opcode:#x}"
            );
        }
    }
}

#[test]
fn a_transaction_through_a_delegation_to_a_verifier_runs_nothing() {
    for prefix in [ECDSA_ENABLED, ECDSA_DISABLED] {
        let mut run = Run::call(&delegation_to(prefix, VERIFIER), ACCOUNT);

        assert!(run.report.is_success(), "{:?}", run.report);
        assert!(run.report.output.is_empty());
        assert_eq!(run.slot(ACCOUNT, 0), U256::zero(), "no code ran");
        assert!(run.in_bal(VERIFIER), "the delegate is recorded");

        let reference = Run::call(&delegation_to(prefix, EMPTY_DELEGATE), ACCOUNT);
        assert_eq!(run.report.gas_used, reference.report.gas_used);
    }
}

#[test]
fn a_frame_through_a_delegation_to_a_verifier_runs_nothing() {
    for prefix in [ECDSA_ENABLED, ECDSA_DISABLED] {
        let mut run = Run::frame(&delegation_to(prefix, VERIFIER), ACCOUNT);

        assert_eq!(run.frame_status(1), FRAME_RECEIPT_STATUS_SUCCESS);
        assert_eq!(run.slot(ACCOUNT, 0), U256::zero(), "no code ran");
        assert!(run.in_bal(VERIFIER), "the delegate is recorded");

        let reference = Run::frame(&delegation_to(prefix, EMPTY_DELEGATE), ACCOUNT);
        assert_eq!(run.report.gas_used, reference.report.gas_used);
    }
}
