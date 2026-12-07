//! Tests for the EIP-8141 rule that only a proof frame invokes a protocol verifier.
//!
//! Any other message call to a protocol verifier halts in the callee.
//! The caller gets `0`, the callee consumes the gas it was given, and a value transfer is rolled back.
//!
//! The transactions run at Hegota with a claim that `SECP256K1_VERIFIER` accepts as calldata.
//! So a call that reached `SECP256K1_VERIFIER` would succeed.
//! A probe contract makes one call with that input.
//! It stores the success flag at slot 0 and the cost of the call at slot 1.

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        Account, Code, EIP1559Transaction, FRAME_TX_LEANSPHINCS_VERIFIER, FRAME_TX_P256_VERIFIER,
        FRAME_TX_SECP256K1_VERIFIER, Fork, Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::gen_db::GeneralizedDatabase,
    environment::{EVMConfig, Environment},
    errors::ExecutionReport,
    precompiles::is_protocol_verifier,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use rustc_hash::FxHashMap;
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use std::sync::Arc;

use crate::levm::test_db::TestDatabase;

const SENDER: u64 = 0x1000;
const PROBE: u64 = 0x2000;
/// An account whose code is an EIP-7702 delegation indicator.
const DELEGATOR: u64 = 0x3000;
/// The account a delegation indicator names; its code stops at once.
const DELEGATE: u64 = 0x4000;
const GAS_LIMIT: u64 = 1_000_000;
/// The three protocol verifiers.
const VERIFIERS: [Address; 3] = [
    FRAME_TX_SECP256K1_VERIFIER,
    FRAME_TX_P256_VERIFIER,
    FRAME_TX_LEANSPHINCS_VERIFIER,
];
/// The gas the probe forwards to its call.
const FORWARDED: u32 = 50_000;

const CALL: u8 = 0xf1;
const CALLCODE: u8 = 0xf2;
const DELEGATECALL: u8 = 0xf4;
const STATICCALL: u8 = 0xfa;

/// The input `key || msg || proof` of a claim that `SECP256K1_VERIFIER` accepts.
fn valid_claim() -> Bytes {
    let secret_key = SecretKey::from_slice(&[0x42; 32]).expect("valid secret key");
    let public_key = PublicKey::from_secret_key(SECP256K1, &secret_key).serialize_uncompressed();
    let signer = Address::from_slice(&keccak(&public_key[1..]).as_bytes()[12..]);

    let msg = keccak(b"EIP-8141");
    let (recovery_id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&Message::from_digest(msg.0), &secret_key)
        .serialize_compact();

    let mut input = H256::from(signer).as_bytes().to_vec();
    input.extend_from_slice(msg.as_bytes());
    input.push(u8::try_from(i32::from(recovery_id)).expect("recovery id is 0 or 1"));
    input.extend_from_slice(&signature);
    Bytes::from(input)
}

/// The probe: `opcode` to `callee` with its calldata as input, forwarding `FORWARDED` gas and,
/// for `CALL` and `CALLCODE`, `value` wei.
fn probe_code(opcode: u8, callee: Address, value: u8) -> Bytes {
    // CALLDATACOPY(0, 0, CALLDATASIZE), then GAS before the call.
    let mut code = vec![0x36, 0x5f, 0x5f, 0x37, 0x5a];
    // Output (0, 32) and input (0, CALLDATASIZE).
    code.extend_from_slice(&[0x60, 0x20, 0x5f, 0x36, 0x5f]);
    if matches!(opcode, CALL | CALLCODE) {
        code.extend_from_slice(&[0x60, value]);
    }
    code.push(0x73); // PUSH20 callee
    code.extend_from_slice(callee.as_bytes());
    code.push(0x63); // PUSH4 gas
    code.extend_from_slice(&FORWARDED.to_be_bytes());
    code.push(opcode);
    // SWAP1, GAS, SWAP1, SUB: the cost of the call, above its success flag.
    code.extend_from_slice(&[0x90, 0x5a, 0x90, 0x03]);
    // SSTORE(1, cost), SSTORE(0, success), STOP.
    code.extend_from_slice(&[0x60, 0x01, 0x55, 0x5f, 0x55, 0x00]);
    Bytes::from(code)
}

/// The code of an account that delegates to `delegate` by EIP-7702.
fn delegation_indicator(delegate: Address) -> Bytes {
    let mut code = vec![0xef, 0x01, 0x00];
    code.extend_from_slice(delegate.as_bytes());
    Bytes::from(code)
}

fn env() -> Environment {
    Environment {
        origin: Address::from_low_u64_be(SENDER),
        gas_limit: GAS_LIMIT,
        config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
        block_number: 1,
        coinbase: Address::from_low_u64_be(0xCCC),
        timestamp: 1000,
        prev_randao: Some(H256::zero()),
        difficulty: U256::zero(),
        slot_number: U256::zero(),
        chain_id: U256::from(1),
        base_fee_per_gas: U256::zero(),
        base_blob_fee_per_gas: U256::from(1),
        gas_price: U256::zero(),
        block_excess_blob_gas: None,
        block_blob_gas_used: None,
        tx_blob_hashes: vec![],
        tx_max_priority_fee_per_gas: None,
        tx_max_fee_per_gas: Some(U256::zero()),
        tx_max_fee_per_blob_gas: None,
        tx_nonce: 0,
        block_gas_limit: GAS_LIMIT * 2,
        is_privileged: false,
        fee_token: None,
        disable_balance_check: true,
        disable_nonce_check: false,
        disable_gas_allowance_check: false,
        disable_sender_eoa_check: false,
        is_system_call: false,
    }
}

struct Run {
    report: ExecutionReport,
    db: GeneralizedDatabase,
}

impl Run {
    /// Seeds `accounts` as `(address, balance, code)` and sends `valid_claim()` to `to` with
    /// `value` wei.
    fn new(to: Address, value: u64, accounts: &[(Address, u64, Bytes)]) -> Self {
        let mut cache: FxHashMap<Address, Account> = FxHashMap::default();
        cache.insert(
            Address::from_low_u64_be(SENDER),
            Account::new(
                U256::from(10u64).pow(18.into()),
                Code::default(),
                0,
                FxHashMap::default(),
            ),
        );
        for (address, balance, code) in accounts {
            cache.insert(
                *address,
                Account::new(
                    U256::from(*balance),
                    Code::from_bytecode(code.clone(), &NativeCrypto),
                    1,
                    FxHashMap::default(),
                ),
            );
        }
        let mut store = TestDatabase::new();
        store.accounts = cache.clone();
        let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(store), cache);

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            to: TxKind::Call(to),
            value: U256::from(value),
            gas_limit: GAS_LIMIT,
            data: valid_claim(),
            ..Default::default()
        });
        let report = VM::new(
            env(),
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .expect("VM::new")
        .execute()
        .expect("execute");
        Run { report, db }
    }

    /// Runs the probe with `opcode` to `callee`, next to `accounts`.
    fn probe(opcode: u8, callee: Address, value: u8, accounts: &[(Address, u64, Bytes)]) -> Self {
        let probe = Address::from_low_u64_be(PROBE);
        let mut seeded = vec![(probe, 1, probe_code(opcode, callee, value))];
        seeded.extend_from_slice(accounts);
        let run = Self::new(probe, 0, &seeded);
        assert!(run.report.is_success(), "the probe halts: {:?}", run.report);
        run
    }

    fn slot(&mut self, slot: u64) -> U256 {
        self.db
            .get_account(Address::from_low_u64_be(PROBE))
            .expect("probe account")
            .storage
            .get(&H256::from_low_u64_be(slot))
            .copied()
            .unwrap_or_default()
    }

    fn balance(&mut self, address: Address) -> U256 {
        self.db.get_account(address).expect("account").info.balance
    }

    /// Asserts that the probe's call halted in the callee: it failed and took all it forwarded.
    fn assert_callee_halted(&mut self) {
        assert_eq!(self.slot(0), U256::zero(), "the call succeeded");
        assert!(
            self.slot(1) > U256::from(FORWARDED),
            "the call cost {}, less than the {FORWARDED} it forwarded",
            self.slot(1)
        );
    }
}

/// The verifier function accepts the claim.
/// So each halt that the tests below assert comes from the call rule, not from a bad claim.
#[test]
fn the_claim_is_one_the_verifier_accepts() {
    let mut gas = u64::from(FORWARDED);
    let output = ethrex_levm::precompiles::secp256k1_verifier(
        &valid_claim(),
        &mut gas,
        Fork::Hegota,
        &NativeCrypto,
    )
    .expect("the claim holds");
    assert_eq!(output.as_ref(), H256::from_low_u64_be(1).as_bytes());
}

#[test]
fn a_call_to_a_protocol_verifier_halts_and_moves_no_value() {
    let mut run = Run::probe(CALL, FRAME_TX_SECP256K1_VERIFIER, 1, &[]);
    run.assert_callee_halted();
    assert_eq!(run.balance(FRAME_TX_SECP256K1_VERIFIER), U256::zero());
    assert_eq!(run.balance(Address::from_low_u64_be(PROBE)), U256::one());
}

#[test]
fn a_callcode_to_a_protocol_verifier_halts() {
    Run::probe(CALLCODE, FRAME_TX_SECP256K1_VERIFIER, 1, &[]).assert_callee_halted();
}

#[test]
fn a_delegatecall_to_a_protocol_verifier_halts() {
    Run::probe(DELEGATECALL, FRAME_TX_SECP256K1_VERIFIER, 0, &[]).assert_callee_halted();
}

#[test]
fn a_staticcall_to_a_protocol_verifier_halts() {
    Run::probe(STATICCALL, FRAME_TX_SECP256K1_VERIFIER, 0, &[]).assert_callee_halted();
}

/// A transaction sent to a protocol verifier fails execution and consumes its gas.
#[test]
fn a_transaction_to_a_protocol_verifier_fails_and_moves_no_value() {
    let mut run = Run::new(FRAME_TX_SECP256K1_VERIFIER, 1, &[]);
    assert!(!run.report.is_success(), "the transaction succeeded");
    assert_eq!(run.report.gas_used, GAS_LIMIT);
    assert_eq!(run.balance(FRAME_TX_SECP256K1_VERIFIER), U256::zero());
}

/// The three verifier addresses are protocol verifiers from Hegota, and not before.
#[test]
fn the_protocol_verifiers_are_claim_only_from_hegota() {
    for verifier in VERIFIERS {
        assert!(is_protocol_verifier(&verifier, Fork::Hegota));
        assert!(!is_protocol_verifier(&verifier, Fork::Amsterdam));
    }
    // An ordinary precompile is not one.
    assert!(!is_protocol_verifier(
        &ethrex_levm::precompiles::P256VERIFY.address,
        Fork::Hegota
    ));
}

/// A delegation indicator stored at a protocol verifier is not followed: the call still halts.
#[test]
fn a_delegation_indicator_at_a_protocol_verifier_is_not_followed() {
    let delegate = Address::from_low_u64_be(DELEGATE);
    for verifier in VERIFIERS {
        let accounts = [
            (verifier, 0, delegation_indicator(delegate)),
            (delegate, 0, Bytes::from_static(&[0x00])),
        ];
        for opcode in [CALL, CALLCODE, DELEGATECALL, STATICCALL] {
            Run::probe(opcode, verifier, 0, &accounts).assert_callee_halted();
        }
    }
}

/// A delegation to a protocol verifier is followed and charged, and runs empty code.
/// Neither the verifier nor code stored at its address runs.
#[test]
fn a_delegation_to_a_protocol_verifier_runs_no_code() {
    let delegator = Address::from_low_u64_be(DELEGATOR);
    for verifier in VERIFIERS {
        let accounts = [
            (delegator, 0, delegation_indicator(verifier)),
            // INVALID, which would fail the call if it ran.
            (verifier, 0, Bytes::from_static(&[0xfe])),
        ];
        for opcode in [CALL, CALLCODE, DELEGATECALL, STATICCALL] {
            let mut run = Run::probe(opcode, delegator, 0, &accounts);
            assert_eq!(run.slot(0), U256::one(), "the call failed");
            // Two cold accesses, the delegating account and the verifier, plus the stack operations.
            let cold = 2 * ethrex_levm::gas_cost::cold_account_access_cost(Fork::Hegota);
            assert!(
                run.slot(1) >= U256::from(cold),
                "the delegate was not charged"
            );
            assert!(run.slot(1) < U256::from(cold + 100), "code ran");
        }
        let run = Run::new(delegator, 0, &accounts);
        assert!(run.report.is_success(), "code ran: {:?}", run.report);
    }
}
