//! EIP-7702, Precompiles: a call that reaches an active precompile through a
//! delegation (`0xef0100`, or EIP-7851's `0xef0101`) executes empty code. The
//! precompile does not run, and neither does any code its address holds in state.
//! The delegation is still paid for and recorded as one to any other delegate: an
//! active precompile is warm from the start of the transaction, so the access
//! costs the same as for the same precompile holding no code.
//!
//! The rule holds for every delegation fork, for a message call, a transaction and,
//! from Hegota, an EIP-8141 frame of any mode, including a sender's `VERIFY` frame,
//! which therefore cannot approve through such a delegation.

use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::types::{
    Account, BlockHeader, Code, EIP1559Transaction, FRAME_RECEIPT_STATUS_SUCCESS, Fork, Frame,
    FrameMode, FrameTransaction, Transaction, TxKind,
};
use ethrex_common::{Address, H160, H256, U256, constants::EMPTY_TRIE_HASH};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::environment::{EVMConfig, Environment};
use ethrex_levm::errors::{ExecutionReport, TxValidationError, VMError};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_storage::Store;
use ethrex_vm::DynVmDatabase;
use rustc_hash::FxHashMap;
use std::sync::Arc;

const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 1_000_000;

/// The identity precompile, active on every fork: had it run, a call with data
/// would return that data.
const PRECOMPILE: Address = H160([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]);
const SENDER: Address = Address::repeat_byte(0x10);
/// An account whose code is a delegation indicator.
const ACCOUNT: Address = Address::repeat_byte(0x20);
/// A contract that calls `ACCOUNT`.
const CALLER: Address = Address::repeat_byte(0x30);
/// An ordinary contract holding `APPROVE_BOTH_CODE`, a delegate a sender can
/// approve through.
const WALLET: Address = Address::repeat_byte(0x40);
/// The sender of the frame transactions, which approves both scopes.
const FRAME_SENDER: Address = Address::repeat_byte(0x50);

const ECDSA_ENABLED: [u8; 3] = [0xef, 0x01, 0x00];
const ECDSA_DISABLED: [u8; 3] = [0xef, 0x01, 0x01];

const CALL: u8 = 0xf1;
const CALLCODE: u8 = 0xf2;
const DELEGATECALL: u8 = 0xf4;
const STATICCALL: u8 = 0xfa;

/// Code stored at the precompile's address, which must never run: it writes slot 0
/// of the account it runs for and returns a word.
const STORED_CODE: &[u8] = &[
    0x60, 0x01, 0x60, 0x00, 0x55, // SSTORE(0, 1)
    0x60, 0x2a, 0x60, 0x00, 0x52, // MSTORE(0, 42)
    0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
];

/// `APPROVE(0, 0, 3)`: the account it runs for approves execution and payment.
const APPROVE_BOTH_CODE: &[u8] = &[0x60, 0x03, 0x60, 0x00, 0x60, 0x00, 0xaa];

/// Four bytes of call data, which the identity precompile would echo.
const DATA: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

// ==================== Bytecode helpers ====================

fn indicator(prefix: [u8; 3], target: Address) -> Bytes {
    [&prefix[..], target.as_bytes()].concat().into()
}

/// Calls `target` with `opcode`, 100,000 gas and `DATA`, storing its result at slot
/// 10 and its `RETURNDATASIZE` at slot 11.
fn caller_code(opcode: u8, target: Address) -> Bytes {
    let mut code = vec![0x63];
    code.extend_from_slice(&DATA);
    code.extend_from_slice(&[0x60, 0x00, 0x52]); // MSTORE(0, DATA): DATA at 28..32
    code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0x04, 0x60, 0x1c]);
    if matches!(opcode, CALL | CALLCODE) {
        code.extend_from_slice(&[0x60, 0x00]);
    }
    code.push(0x73);
    code.extend_from_slice(target.as_bytes());
    code.extend_from_slice(&[0x62, 0x01, 0x86, 0xa0, opcode]);
    code.extend_from_slice(&[0x60, 0x0a, 0x55]); // SSTORE(10, result)
    code.extend_from_slice(&[0x3d, 0x60, 0x0b, 0x55]); // SSTORE(11, RETURNDATASIZE)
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

struct Run {
    report: ExecutionReport,
    db: GeneralizedDatabase,
}

fn execute(
    mut db: GeneralizedDatabase,
    env: Environment,
    tx: &Transaction,
) -> (Result<ExecutionReport, VMError>, GeneralizedDatabase) {
    let result = {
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
        vm.execute()
    };
    (result, db)
}

impl Run {
    /// A call from `SENDER` to `to` with `DATA`, with `accounts` in state.
    fn call(fork: Fork, accounts: &[SeededAccount], to: Address) -> Self {
        let mut seeded = accounts.to_vec();
        seeded.push((SENDER, Bytes::new()));
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: CHAIN_ID,
            max_fee_per_gas: 1,
            gas_limit: GAS_LIMIT,
            to: TxKind::Call(to),
            data: Bytes::from_static(&DATA),
            ..Default::default()
        });
        let (result, db) = execute(seeded_db(&seeded), env(fork, SENDER, GAS_LIMIT), &tx);
        let report = result.expect("the transaction is valid");
        Run { report, db }
    }

    /// The frame transaction of `sender`, `accounts` in state, with `frames`.
    fn frames(
        accounts: &[SeededAccount],
        sender: Address,
        frames: Vec<Frame>,
    ) -> (Result<ExecutionReport, VMError>, GeneralizedDatabase) {
        let tx = FrameTransaction {
            chain_id: CHAIN_ID,
            nonce_keys: vec![],
            // `seeded_db` gives an account with code nonce 1.
            nonce: 1,
            sender,
            frames,
            max_fee: U256::from(10u64).pow(18.into()),
            max_priority_fee_per_gas: U256::one(),
            blob_versioned_hashes: Vec::new(),
            inner_hash: Default::default(),
            cached_canonical: Default::default(),
        };
        let mut environment = env(Fork::Hegota, sender, tx.max_gas());
        environment.tx_nonce = tx.nonce;
        environment.gas_price = tx
            .fee_budget(environment.base_fee_per_gas, U256::zero())
            .expect("the fee budget covers the base fee")
            .gas_price;
        execute(
            seeded_db(accounts),
            environment,
            &Transaction::FrameTransaction(tx),
        )
    }

    /// A frame transaction of `FRAME_SENDER` whose second frame, in `mode`,
    /// targets `ACCOUNT` with `DATA`.
    fn frame(accounts: &[SeededAccount], mode: FrameMode) -> Self {
        let mut seeded = accounts.to_vec();
        seeded.push((FRAME_SENDER, Bytes::from_static(APPROVE_BOTH_CODE)));
        let (result, db) = Self::frames(
            &seeded,
            FRAME_SENDER,
            vec![
                frame(FrameMode::Verify, 0x03, FRAME_SENDER, Bytes::new()),
                frame(mode, 0, ACCOUNT, Bytes::from_static(&DATA)),
            ],
        );
        let report = result.expect("the transaction is valid");
        Run { report, db }
    }

    fn slot(&self, address: Address, slot: u8) -> U256 {
        self.db
            .current_accounts_state
            .get(&address)
            .and_then(|account| account.storage.get(&H256::from_low_u64_be(slot.into())))
            .copied()
            .unwrap_or_default()
    }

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

fn frame(mode: FrameMode, flags: u8, target: Address, data: Bytes) -> Frame {
    Frame {
        mode: u8::from(mode),
        flags,
        target: Some(target),
        gas_limit: 200_000,
        state_gas_limit: 1_000_000,
        value: U256::zero(),
        data,
    }
}

/// `ACCOUNT` delegating to the precompile, which holds `code` in state unless it
/// is empty.
fn delegation_to_precompile(prefix: [u8; 3], code: &'static [u8]) -> Vec<SeededAccount> {
    let mut accounts = vec![(ACCOUNT, indicator(prefix, PRECOMPILE))];
    if !code.is_empty() {
        accounts.push((PRECOMPILE, Bytes::from_static(code)));
    }
    accounts
}

// ==================== Message calls ====================

#[test]
fn a_message_call_through_a_delegation_to_a_precompile_holding_code_runs_nothing() {
    for fork in [Fork::Prague, Fork::Hegota] {
        let prefixes: &[[u8; 3]] = if fork >= Fork::Hegota {
            &[ECDSA_ENABLED, ECDSA_DISABLED]
        } else {
            &[ECDSA_ENABLED]
        };
        for &prefix in prefixes {
            for opcode in [CALL, CALLCODE, DELEGATECALL, STATICCALL] {
                let case = format!("{fork:?} {prefix:02x?} {opcode:#x}");
                let mut accounts = delegation_to_precompile(prefix, STORED_CODE);
                accounts.push((CALLER, caller_code(opcode, ACCOUNT)));
                let mut run = Run::call(fork, &accounts, CALLER);

                assert!(run.report.is_success(), "{case}: {:?}", run.report);
                assert_eq!(run.slot(CALLER, 10), U256::one(), "{case}: succeeds");
                assert_eq!(
                    run.slot(CALLER, 11),
                    U256::zero(),
                    "{case}: neither the stored code nor the precompile ran"
                );
                for address in [ACCOUNT, CALLER, PRECOMPILE] {
                    assert_eq!(
                        run.slot(address, 0),
                        U256::zero(),
                        "{case}: the stored code wrote {address:?}"
                    );
                }

                // The delegation is charged and recorded as one to the same precompile
                // without code.
                let mut accounts = delegation_to_precompile(prefix, &[]);
                accounts.push((CALLER, caller_code(opcode, ACCOUNT)));
                let mut reference = Run::call(fork, &accounts, CALLER);
                assert_eq!(
                    run.report.gas_used, reference.report.gas_used,
                    "{case}: charged as an empty delegate"
                );
                assert_eq!(
                    run.in_bal(PRECOMPILE),
                    reference.in_bal(PRECOMPILE),
                    "{case}: recorded as an empty delegate"
                );
            }
        }
    }
}

// ==================== Transactions ====================

#[test]
fn a_transaction_through_a_delegation_to_a_precompile_holding_code_runs_nothing() {
    for fork in [Fork::Prague, Fork::Hegota] {
        let mut run = Run::call(
            fork,
            &delegation_to_precompile(ECDSA_ENABLED, STORED_CODE),
            ACCOUNT,
        );

        assert!(run.report.is_success(), "{fork:?}: {:?}", run.report);
        assert!(
            run.report.output.is_empty(),
            "{fork:?}: neither the stored code nor the precompile ran"
        );
        assert_eq!(run.slot(ACCOUNT, 0), U256::zero(), "{fork:?}: no code ran");

        let mut reference = Run::call(fork, &delegation_to_precompile(ECDSA_ENABLED, &[]), ACCOUNT);
        assert_eq!(run.report.gas_used, reference.report.gas_used, "{fork:?}");
        assert_eq!(
            run.in_bal(PRECOMPILE),
            reference.in_bal(PRECOMPILE),
            "{fork:?}"
        );
    }
}

// ==================== Frames ====================

#[test]
fn a_frame_through_a_delegation_to_a_precompile_holding_code_runs_nothing() {
    for prefix in [ECDSA_ENABLED, ECDSA_DISABLED] {
        for mode in [FrameMode::Default, FrameMode::Sender] {
            let case = format!("{prefix:02x?} {mode:?}");
            let mut run = Run::frame(&delegation_to_precompile(prefix, STORED_CODE), mode);

            assert_eq!(
                run.frame_status(1),
                FRAME_RECEIPT_STATUS_SUCCESS,
                "{case}: {:?}",
                run.report
            );
            assert!(
                run.report.output.is_empty(),
                "{case}: neither the stored code nor the precompile ran"
            );
            assert_eq!(run.slot(ACCOUNT, 0), U256::zero(), "{case}: no code ran");

            let mut reference = Run::frame(&delegation_to_precompile(prefix, &[]), mode);
            assert_eq!(run.report.gas_used, reference.report.gas_used, "{case}");
            assert_eq!(
                run.in_bal(PRECOMPILE),
                reference.in_bal(PRECOMPILE),
                "{case}"
            );
        }
    }
}

#[test]
fn a_sender_delegating_to_a_precompile_holding_approving_code_does_not_approve() {
    for prefix in [ECDSA_ENABLED, ECDSA_DISABLED] {
        let verify = || vec![frame(FrameMode::Verify, 0x03, ACCOUNT, Bytes::new())];

        // The same code approves through a delegation to an ordinary contract.
        let (result, _) = Run::frames(
            &[
                (ACCOUNT, indicator(prefix, WALLET)),
                (WALLET, Bytes::from_static(APPROVE_BOTH_CODE)),
            ],
            ACCOUNT,
            verify(),
        );
        let report = result.unwrap_or_else(|error| {
            panic!("{prefix:02x?}: a sender delegating to a wallet did not approve: {error:?}")
        });
        assert_eq!(
            report.frame_results.expect("frames")[0].0,
            FRAME_RECEIPT_STATUS_SUCCESS
        );

        // Through a delegation to a precompile holding it, the code never runs.
        let (result, _) = Run::frames(
            &[
                (ACCOUNT, indicator(prefix, PRECOMPILE)),
                (PRECOMPILE, Bytes::from_static(APPROVE_BOTH_CODE)),
            ],
            ACCOUNT,
            verify(),
        );
        assert!(
            matches!(
                &result,
                Err(VMError::TxValidation(error))
                    if matches!(**error, TxValidationError::InvalidFrameTransaction)
            ),
            "{prefix:02x?}: a sender approved through code stored at a precompile: {result:?}"
        );
    }
}
