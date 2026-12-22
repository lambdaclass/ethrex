//! Fixtures the tests of the runner's entry points share: a state test of one EIP-8141 frame
//! transaction, and the state running it leaves.

use ethrex_common::{
    Address, Bytes, H256, U256,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, Frame, FrameMode, FrameTransaction, GenesisAccount,
        Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::ExecutionReport,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_vm::system_contracts::{
    AMSTERDAM_REQUEST_PREDEPLOYS, HEGOTA_REQUEST_PREDEPLOYS, PRAGUE_SYSTEM_CONTRACTS,
};

use crate::modules::{
    runner::{frame_tx_from_txbytes, get_tx_from_test_case, get_vm_env_for_test},
    types::{Test, Tests},
    utils::load_initial_state,
};

pub const SENDER: Address = Address::repeat_byte(0x51);
pub const STORER: Address = Address::repeat_byte(0x52);

/// A frame transaction of `SENDER`: a VERIFY frame whose sender approves execution and
/// payment, then a SENDER frame that calls `STORER`, which writes a new storage slot, charged
/// both execution and state gas.
pub fn frame_tx() -> FrameTransaction {
    FrameTransaction {
        chain_id: U256::one(),
        sender: SENDER,
        frames: vec![
            Frame {
                mode: u8::from(FrameMode::Verify),
                flags: APPROVE_EXECUTION_AND_PAYMENT,
                target: SENDER,
                gas_limit: 50_000,
                ..Default::default()
            },
            Frame {
                mode: u8::from(FrameMode::Sender),
                target: STORER,
                gas_limit: 100_000,
                state_gas_limit: 1_000_000,
                ..Default::default()
            },
        ],
        max_fee: U256::from(10).pow(18.into()),
        max_priority_fee_per_gas: U256::one(),
        ..Default::default()
    }
}

/// The typed encoding of `tx`, a fixture's `txbytes`.
pub fn txbytes(tx: FrameTransaction) -> Bytes {
    Transaction::FrameTransaction(tx)
        .encode_canonical_to_vec()
        .into()
}

/// A state test, at `fork`, of [`frame_tx`]. The post-state root is left zero.
pub fn frame_fixture(fork: &str) -> Test {
    let tx = frame_tx();
    let account = |balance: &str, code: &str| {
        serde_json::json!({
            "balance": balance, "code": code, "nonce": "0x0", "storage": {},
        })
    };
    let mut pre = serde_json::Map::new();
    // APPROVE of the scope 3, both.
    pre.insert(
        format!("{SENDER:#x}"),
        account("0x56bc75e2d63100000", "0x600360006000aa00"),
    );
    // SSTORE(0, 1).
    pre.insert(format!("{STORER:#x}"), account("0x0", "0x60015f5500"));
    // A block is invalid without code at the request predeploys: here it makes none.
    for predeploy in PRAGUE_SYSTEM_CONTRACTS
        .iter()
        .chain(&AMSTERDAM_REQUEST_PREDEPLOYS)
        .chain(&HEGOTA_REQUEST_PREDEPLOYS)
    {
        pre.insert(format!("{:#x}", predeploy.address), account("0x0", "0x00"));
    }
    let fixture = serde_json::json!({"frames": {
        "env": {
            "currentCoinbase": "0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba",
            "currentDifficulty": "0x0",
            "currentRandom": H256::zero(),
            "currentGasLimit": "0x1c9c380",
            "currentNumber": "0x1",
            "currentTimestamp": "0x3e8",
            "currentBaseFee": "0x7",
            "currentExcessBlobGas": "0x0",
        },
        "pre": pre,
        "transaction": {
            "nonce": "0x0",
            "gasLimit": [format!("{:#x}", Transaction::FrameTransaction(tx.clone()).gas_limit())],
            "to": STORER,
            "value": ["0x0"],
            "data": ["0x"],
            "sender": SENDER,
            "maxPriorityFeePerGas": "0x1",
            "frames": [],
        },
        "post": {fork: [{
            "hash": H256::zero(),
            "logs": H256::zero(),
            "indexes": {"data": 0, "gas": 0, "value": 0},
            "txbytes": format!("0x{}", hex::encode(txbytes(tx))),
        }]},
    }});
    let mut tests: Tests = serde_json::from_value(fixture).expect("the fixture parses");
    let test = tests.0.remove(0);
    assert_eq!(test.test_cases.len(), 1);
    test
}

/// Runs the frame transaction of `test`, a [`frame_fixture`], by itself, and returns its
/// report with the root of the state it leaves, built as a genesis rather than taken from the
/// execution: the slot written, and the gas spent paid by the sender, the base fee of each unit
/// burned and its tip of 1 wei paid to the coinbase.
pub async fn run_alone(test: &Test) -> (ExecutionReport, H256) {
    let test_case = &test.test_cases[0];
    let (mut db, _, _, genesis) = load_initial_state(test, &test_case.fork, false)
        .await
        .unwrap();
    let tx = get_tx_from_test_case(test_case, frame_tx_from_txbytes(test_case))
        .await
        .unwrap();
    let env = get_vm_env_for_test(test.env, test_case, &tx).unwrap();
    let price = env.base_fee_per_gas + 1;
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

    let mut post = genesis;
    let sender = post.alloc.get_mut(&SENDER).unwrap();
    sender.nonce = 1;
    sender.balance -= price * report.gas_spent;
    let storer = post.alloc.get_mut(&STORER).unwrap();
    storer.storage.insert(U256::zero(), U256::one());
    post.alloc.insert(
        test.env.current_coinbase,
        GenesisAccount {
            balance: report.gas_spent.into(),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    let root = post.compute_state_root();
    (report, root)
}
