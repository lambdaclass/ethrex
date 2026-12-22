//! Runs `NativeRollup.sol` in LEVM, on the fork that has the EXECUTE precompile, to check the
//! limits it puts on `l2GasLimit` and on messages against what the block producer and
//! `advance()` can do. The contract never changes once deployed, so a limit it gets wrong cannot
//! be fixed in place.
//!
//! Requires `solc`.

#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use ethrex_common::constants::TX_MAX_GAS_LIMIT_AMSTERDAM;
use ethrex_common::evm::calculate_create_address;
use ethrex_common::types::stateless_ssz::{
    Bytes20, ExecutionPayload, ExecutionRequests, NewPayloadRequest, STATELESS_INPUT_SCHEMA_ID,
    SszExecutionWitness, SszStatelessInput, SszStatelessValidationResult,
};
use ethrex_common::types::{
    Account, BlockHeader, ChainConfig, Code, EIP1559Transaction, Fork, MAX_TX_SIZE, Transaction,
    TxKind,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_l2::sequencer::native_rollup::block_producer::relayer_tx_gas_limit;
use ethrex_l2::sequencer::native_rollup::settlement::{
    BLOCK_INPUT_RESERVE, MIN_L2_GAS_LIMIT, advance_calldata, advance_gas_limit,
    advance_regular_gas, advance_tx_size, can_settle,
};
use ethrex_l2::sequencer::native_rollup::types::L1Message;
use ethrex_l2_common::calldata::Value;
use ethrex_l2_common::merkle_tree::compute_merkle_root;
use ethrex_l2_sdk::{calldata::encode_calldata, compile_contract};
use ethrex_levm::StatelessValidator;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::environment::{EVMConfig, Environment};
use ethrex_levm::errors::{ExecutionReport, VMError};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use libssz::SszEncode;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use crate::levm::test_db::TestDatabase;

const L2_CHAIN_ID: u64 = 33;
const ADVANCER: Address = Address::repeat_byte(0xad);
/// The recipient and the beneficiary of the messages.
const RECIPIENT: Address = Address::repeat_byte(0x22);
const REFUND_TO: Address = Address::repeat_byte(0x33);
const GENESIS_BLOCK_HASH: H256 = H256::repeat_byte(0x99);
/// More than any transaction here needs.
const L1_BLOCK_GAS_LIMIT: u64 = 200_000_000;

/// The creation bytecode of `NativeRollup.sol`, compiled as `cmd/ethrex/build_l2.rs` does.
static NATIVE_ROLLUP: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/l2/contracts/src/nativeRollup/l1"
    );
    let dir = Path::new(dir);
    let contract = dir.join("NativeRollup.sol");
    let out = tempfile::tempdir().unwrap();
    compile_contract(
        out.path(),
        &contract,
        false,
        false,
        None,
        &[dir],
        Some(999_999),
    )
    .unwrap();
    let bytecode = std::fs::read_to_string(out.path().join("solc_out/NativeRollup.bin")).unwrap();
    hex::decode(bytecode.trim()).unwrap()
});

/// Accepts every block.
struct AcceptingValidator;

impl StatelessValidator for AcceptingValidator {
    fn verify(&self, input: &SszStatelessInput) -> Result<Vec<u8>, VMError> {
        let result = SszStatelessValidationResult {
            new_payload_request_root: [0; 32],
            successful_validation: true,
            chain_id: input.chain_id,
            schema_id: STATELESS_INPUT_SCHEMA_ID,
        };
        let mut bytes = Vec::new();
        result.ssz_append(&mut bytes);
        Ok(bytes)
    }
}

/// An L1 with a `NativeRollup` contract.
struct L1 {
    db: GeneralizedDatabase,
    contract: Address,
    l2_gas_limit: u64,
}

fn send(db: &mut GeneralizedDatabase, to: TxKind, data: Bytes, gas_limit: u64) -> ExecutionReport {
    let env = Environment {
        origin: ADVANCER,
        gas_limit,
        config: EVMConfig::new(Fork::LStar, EVMConfig::canonical_values(Fork::LStar)),
        block_number: 1,
        timestamp: 1_000,
        chain_id: U256::one(),
        block_gas_limit: L1_BLOCK_GAS_LIMIT,
        disable_balance_check: true,
        disable_nonce_check: true,
        ..Default::default()
    };
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        gas_limit,
        to,
        data,
        ..Default::default()
    });
    VM::new(
        env,
        db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        Some(&AcceptingValidator),
    )
    .unwrap()
    .execute()
    .unwrap()
}

/// Whether the call failed with `reason`.
fn reverts_with(report: &ExecutionReport, reason: &str) -> bool {
    !report.is_success()
        && report
            .output
            .windows(reason.len())
            .any(|bytes| bytes == reason.as_bytes())
}

/// Deploys the contract with `l2_gas_limit`, or returns the report of the failed deployment.
fn deploy(l2_gas_limit: U256) -> Result<L1, Box<ExecutionReport>> {
    let sender = Account::new(U256::MAX / 2, Code::default(), 0, FxHashMap::default());
    let accounts = FxHashMap::from_iter([(ADVANCER, sender)]);
    let mut db =
        GeneralizedDatabase::new_with_account_state(Arc::new(TestDatabase::new()), accounts);
    let arguments = encode_calldata(
        "constructor(bytes32,bytes32,uint256,uint256,address,uint256)",
        &[
            Value::FixedBytes(Bytes::from(vec![0x77; 32])),
            Value::FixedBytes(Bytes::copy_from_slice(GENESIS_BLOCK_HASH.as_bytes())),
            Value::Uint(l2_gas_limit),
            Value::Uint(U256::from(L2_CHAIN_ID)),
            Value::Address(ADVANCER),
            Value::Uint(U256::zero()),
        ],
    )
    .unwrap();
    let code = [NATIVE_ROLLUP.as_slice(), &arguments[4..]].concat();
    let report = send(&mut db, TxKind::Create, Bytes::from(code), 60_000_000);
    if !report.is_success() {
        return Err(Box::new(report));
    }
    Ok(L1 {
        db,
        contract: calculate_create_address(ADVANCER, 0),
        l2_gas_limit: l2_gas_limit.try_into().unwrap(),
    })
}

impl L1 {
    fn send_l1_message(&mut self, gas_limit: u64, data: Vec<u8>) -> ExecutionReport {
        self.send_l1_message_with_refund_to(REFUND_TO, gas_limit, data)
    }

    fn send_l1_message_with_refund_to(
        &mut self,
        refund_to: Address,
        gas_limit: u64,
        data: Vec<u8>,
    ) -> ExecutionReport {
        let message = encode_calldata(
            "sendL1Message(address,address,uint256,bytes)",
            &[
                Value::Address(RECIPIENT),
                Value::Address(refund_to),
                Value::Uint(U256::from(gas_limit)),
                Value::Bytes(Bytes::from(data)),
            ],
        )
        .unwrap();
        // The contract burns the gas the message asks for.
        let own_gas = 2_000_000 + 64 * message.len() as u64;
        let to = TxKind::Call(self.contract);
        send(&mut self.db, to, Bytes::from(message), own_gas + gas_limit)
    }

    /// Calls `advance()` for the first block after genesis, with an EXECUTE input of `input_len`
    /// bytes, that processes the `l1_messages` messages of the contract.
    fn advance(&mut self, input_len: usize, l1_messages: &[H256]) -> ExecutionReport {
        let input = execute_input(
            self.l2_gas_limit,
            input_len,
            compute_merkle_root(l1_messages),
        );
        let gas_limit = advance_gas_limit(self.l2_gas_limit, input_len, l1_messages.len());
        let advance = advance_calldata(Bytes::from(input), l1_messages.len() as u16).unwrap();
        let to = TxKind::Call(self.contract);
        send(&mut self.db, to, advance, gas_limit)
    }

    fn block_number(&mut self) -> U256 {
        let selector = encode_calldata("blockNumber()", &[]).unwrap();
        let to = TxKind::Call(self.contract);
        let report = send(&mut self.db, to, Bytes::from(selector), 100_000);
        U256::from_big_endian(&report.output)
    }
}

/// An EXECUTE input of `len` bytes, most of them not zero, for the first block after genesis.
fn execute_input(gas_limit: u64, len: usize, l1_messages_root: H256) -> Vec<u8> {
    let encode = |node_len: usize| {
        let node = vec![0xff; node_len].try_into().unwrap();
        let input = SszStatelessInput {
            new_payload_request: NewPayloadRequest {
                execution_payload: ExecutionPayload {
                    parent_hash: GENESIS_BLOCK_HASH.0,
                    fee_recipient: Bytes20([0; 20]),
                    state_root: [0x33; 32],
                    receipts_root: [0x44; 32],
                    logs_bloom: vec![0; 256].try_into().unwrap(),
                    prev_randao: [0; 32],
                    block_number: 1,
                    gas_limit,
                    gas_used: 0,
                    timestamp: 1,
                    extra_data: vec![].try_into().unwrap(),
                    base_fee_per_gas: [0; 32],
                    block_hash: [0x66; 32],
                    transactions: Vec::new().into(),
                    withdrawals: Vec::new().into(),
                    blob_gas_used: 0,
                    excess_blob_gas: 0,
                    block_access_list: Vec::new().into(),
                    slot_number: 1,
                },
                versioned_hashes: Default::default(),
                parent_beacon_block_root: l1_messages_root.0,
                execution_requests: ExecutionRequests {
                    deposits: Vec::new().into(),
                    withdrawals: Vec::new().into(),
                    consolidations: Vec::new().into(),
                    builder_deposits: Vec::new().into(),
                    builder_exits: Vec::new().into(),
                },
            },
            witness: SszExecutionWitness {
                state: vec![node].into(),
                codes: Vec::new().into(),
                headers: vec![].try_into().unwrap(),
            },
            chain_id: L2_CHAIN_ID,
        };
        let mut bytes = STATELESS_INPUT_SCHEMA_ID.to_be_bytes().to_vec();
        input.ssz_append(&mut bytes);
        bytes
    };
    let input = encode(len - encode(0).len());
    assert_eq!(input.len(), len);
    input
}

/// The largest number for which `accepts` is true, if it is for all those up to it.
fn largest(accepts: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, 1 << 25);
    assert!(accepts(low) && !accepts(high));
    while high - low > 1 {
        let middle = (low + high) / 2;
        if accepts(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// The highest `l2GasLimit` whose blocks can be settled with a message that has no data.
fn highest_l2_gas_limit() -> u64 {
    largest(|l2_gas_limit| can_settle(l2_gas_limit as u64, BLOCK_INPUT_RESERVE, 1)) as u64
}

/// The lowest `l2GasLimit` whose blocks can deliver a message: one without data that asks for 1
/// gas.
fn lowest_l2_gas_limit() -> u64 {
    let message = L1Message {
        sender: Address::zero(),
        to: Address::zero(),
        refund_to: Address::zero(),
        nonce: U256::zero(),
        value: U256::zero(),
        gas_limit: 1,
        data: Bytes::new(),
        data_hash: keccak([]),
    };
    let header = BlockHeader {
        gas_limit: 1_000_000,
        ..Default::default()
    };
    let chain_config = ChainConfig {
        amsterdam_time: Some(0),
        ..Default::default()
    };
    // `sendL1Message` takes 63/64 of the gas that the relayer tx leaves, rounded down, so it
    // takes 2 for a message to have 1.
    relayer_tx_gas_limit(&message, &header, &chain_config).unwrap() + 1
}

/// The constructor takes an `l2GasLimit` if a block with it can deliver a message without data,
/// by the rule of `sendL1Message` itself, and can be settled. At the lowest one, the only
/// message `sendL1Message` takes is one without data that asks for 1 gas.
#[test]
fn constructor_takes_only_l2_gas_limits_that_deliver_messages_and_settle() {
    let (lowest, highest) = (lowest_l2_gas_limit(), highest_l2_gas_limit());
    // What the deployer checks before it sends the contract.
    assert_eq!(lowest, MIN_L2_GAS_LIMIT);
    for too_low in [0, 1, lowest - 2, lowest - 1] {
        let report = deploy(U256::from(too_low)).err().expect("a revert");
        assert!(reverts_with(&report, "l2GasLimit too small"), "{too_low}");
    }
    let cap = U256::from(TX_MAX_GAS_LIMIT_AMSTERDAM);
    for too_high in [
        U256::from(highest + 1),
        cap,
        cap + 1,
        U256::from(30_000_000),
        U256::MAX,
    ] {
        let report = deploy(too_high).err().expect("a revert");
        assert!(
            reverts_with(&report, "l2GasLimit exceeds single-tx re-execution cap"),
            "{too_high}"
        );
    }

    let mut l1 = deploy(U256::from(lowest)).expect("the lowest limit");
    assert!(l1.send_l1_message(1, vec![]).is_success());
    let report = l1.send_l1_message(2, vec![]);
    assert!(reverts_with(&report, "gasLimit exceeds includable limit"));
    let report = l1.send_l1_message(1, vec![0xff]);
    assert!(reverts_with(&report, "data exceeds includable limit"));

    // The limit the docs and the Makefile use, and the highest one.
    for l2_gas_limit in [15_000_000, highest] {
        let mut l1 = deploy(U256::from(l2_gas_limit)).expect("a contract");
        assert!(l1.send_l1_message(100_000, vec![]).is_success());
    }
}

/// `sendL1Message` takes a message only with a beneficiary that can reclaim its value if its call
/// fails on the L2: nobody can from the zero address.
#[test]
fn send_l1_message_takes_no_message_without_a_beneficiary() {
    let mut l1 = deploy(U256::from(15_000_000)).expect("a contract");
    let report = l1.send_l1_message_with_refund_to(Address::zero(), 1, vec![]);
    assert!(reverts_with(&report, "refundTo is zero"));
    assert!(l1.send_l1_message(1, vec![]).is_success());
}

/// `sendL1Message` takes a message only if `advance()` can settle the block that delivers it,
/// whose EXECUTE input has the data of the message. That is, if one L1 transaction has the gas
/// for it, and, with a low `l2GasLimit`, if it is not over the size that L1 nodes take.
#[test]
fn send_l1_message_takes_only_data_that_settles() {
    for l2_gas_limit in [12_000_000, 15_000_000, highest_l2_gas_limit()] {
        let most = largest(|len| can_settle(l2_gas_limit, BLOCK_INPUT_RESERVE + len, 1));
        let input_len = BLOCK_INPUT_RESERVE + most + 1;
        let over_size = advance_tx_size(input_len) > MAX_TX_SIZE;
        let over_gas = advance_regular_gas(l2_gas_limit, input_len, 1) > TX_MAX_GAS_LIMIT_AMSTERDAM;
        assert_eq!(
            (over_size, over_gas),
            (l2_gas_limit == 12_000_000, l2_gas_limit != 12_000_000)
        );
        let mut l1 = deploy(U256::from(l2_gas_limit)).expect("a contract");
        let report = l1.send_l1_message(1, vec![0xff; most]);
        assert!(
            report.is_success(),
            "l2GasLimit {l2_gas_limit}: {most} bytes"
        );
        let report = l1.send_l1_message(1, vec![0xff; most + 1]);
        assert!(
            reverts_with(&report, "data exceeds includable limit"),
            "l2GasLimit {l2_gas_limit}: {most} bytes and one more"
        );
    }
}

/// `advance()` settles every block that `can_settle` accepts: with the most input it accepts,
/// none of it zero bytes, which cost less, and the gas limit the advancer gives the transaction.
/// The first call is the one that writes the most new storage.
#[test]
fn advance_settles_the_largest_blocks_the_producer_makes() {
    for l2_gas_limit in [
        lowest_l2_gas_limit(),
        5_000_000,
        12_000_000,
        15_000_000,
        highest_l2_gas_limit(),
    ] {
        for messages in [0, 1, 2, 33] {
            let case = format!("l2GasLimit {l2_gas_limit}, {messages} L1 messages");
            let mut l1 = deploy(U256::from(l2_gas_limit)).expect("a contract");
            let hashes: Vec<H256> = (0..messages)
                .map(|nonce| {
                    let report = l1.send_l1_message(1, vec![]);
                    assert!(report.is_success(), "{case}");
                    let message = L1Message {
                        sender: ADVANCER,
                        to: RECIPIENT,
                        refund_to: REFUND_TO,
                        nonce: U256::from(nonce),
                        value: U256::zero(),
                        gas_limit: 1,
                        data: Bytes::new(),
                        data_hash: keccak([]),
                    };
                    message.compute_hash()
                })
                .collect();
            let input_len = largest(|len| can_settle(l2_gas_limit, len, messages));
            let report = l1.advance(input_len, &hashes);
            assert!(
                report.is_success(),
                "{case}, input of {input_len} bytes: {report:?}"
            );
            assert_eq!(l1.block_number(), U256::one(), "{case}");
        }
    }
}

/// The bound keeps what a call leaves its caller, a 64th of the gas, so it is somewhat under what
/// `advance()` can settle. With a quarter more input than it allows, `advance()` cannot settle the
/// block, whatever its gas limit.
#[test]
fn advance_runs_out_of_gas_past_the_bound() {
    let l2_gas_limit = 15_000_000;
    let most = largest(|len| can_settle(l2_gas_limit, len, 0));
    let mut l1 = deploy(U256::from(l2_gas_limit)).expect("a contract");
    let report = l1.advance(most + most / 4, &[]);
    assert!(!report.is_success());
    assert_eq!(l1.block_number(), U256::zero());
}
