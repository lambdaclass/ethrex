//! Fixtures the tests of the runner's entry points share: a state test of one EIP-8141 frame
//! transaction, and the state running it leaves.

use ethrex_common::{
    Address, Bytes, H256, U256,
    types::{
        APPROVE_EXECUTION_AND_PAYMENT, Frame, FrameMode, FrameTransaction, GenesisAccount,
        Transaction, TxType,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::ExecutionReport,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_rlp::{encode::RLPEncode, structs::Encoder};
use ethrex_vm::system_contracts::{
    AMSTERDAM_REQUEST_PREDEPLOYS, HEGOTA_REQUEST_PREDEPLOYS, PRAGUE_SYSTEM_CONTRACTS,
};

use crate::modules::{
    runner::{decode_txbytes, get_tx_from_test_case, get_vm_env_for_test},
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

/// The RLP list of these encoded items.
pub fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let mut list = Vec::new();
    Encoder::new(&mut list).encode_raw(&items.concat()).finish();
    list
}

/// The `txbytes` of [`frame_tx`] with a fault that keeps them from decoding, for each such
/// fault: what it is, and whether it is an integer wider than its type.
pub fn undecodable_frame_txs() -> Vec<(&'static str, Bytes, bool)> {
    // An RLP string of `len` bytes, and one whose first is zero.
    let wide = |len: usize| Bytes::from(vec![0xff; len]).encode_to_vec();
    let leading_zero = |len: usize| {
        let mut bytes = vec![0xff; len];
        bytes[0] = 0;
        Bytes::from(bytes).encode_to_vec()
    };
    let cut_short = |mut rlp: Vec<u8>| {
        rlp.pop();
        rlp
    };
    let string = |rlp: Vec<u8>| Bytes::from(rlp).encode_to_vec();
    // `items` with `rlp` in place of the one at `position`.
    let replaced = |items: &[Vec<u8>], position: usize, rlp: Vec<u8>| {
        let mut items = items.to_vec();
        items[position] = rlp;
        items
    };
    let encoded = |fields: &[Vec<u8>]| -> Bytes {
        [vec![TxType::Frame as u8], rlp_list(fields)]
            .concat()
            .into()
    };

    let tx = frame_tx();
    let fields = [
        tx.chain_id.encode_to_vec(),
        tx.nonce_keys.encode_to_vec(),
        tx.nonce.encode_to_vec(),
        tx.sender.encode_to_vec(),
        tx.frames.encode_to_vec(),
        (tx.max_fee, tx.max_priority_fee_per_gas).encode_to_vec(),
        tx.blob_versioned_hashes.encode_to_vec(),
    ];
    let first_frame = tx.frames[0].encode_to_vec();
    let frame = &tx.frames[1];
    let frame_fields = [
        u64::from(frame.mode).encode_to_vec(),
        u64::from(frame.flags).encode_to_vec(),
        frame.target.encode_to_vec(),
        (frame.gas_limit, frame.state_gas_limit).encode_to_vec(),
        frame.value.encode_to_vec(),
        frame.data.encode_to_vec(),
    ];
    let with_field = |position: usize, rlp: Vec<u8>| encoded(&replaced(&fields, position, rlp));
    let with_keys = |keys: &[Vec<u8>]| with_field(1, rlp_list(keys));
    // With `rlp` for the second frame, after one that decodes.
    let with_frame = |rlp: Vec<u8>| with_field(4, rlp_list(&[first_frame.clone(), rlp]));
    let frame_with =
        |position: usize, rlp: Vec<u8>| rlp_list(&replaced(&frame_fields, position, rlp));
    let with_frame_field = |position: usize, rlp: Vec<u8>| with_frame(frame_with(position, rlp));
    let with_limits = |limits: &[Vec<u8>]| with_frame_field(3, rlp_list(limits));
    let zero = 0u64.encode_to_vec();
    // Without a fault these are the bytes of a transaction that decodes.
    assert_eq!(encoded(&fields), txbytes(tx.clone()));
    assert_eq!(rlp_list(&frame_fields), frame.encode_to_vec());

    let too_wide = [
        ("a chain id of 33 bytes", with_field(0, wide(33))),
        ("a nonce key of 33 bytes", with_keys(&[wide(33)])),
        (
            "a nonce key of 64 bytes after one of 32",
            with_keys(&[wide(32), wide(64)]),
        ),
        ("a nonce of 9 bytes", with_field(2, wide(9))),
        ("a frame mode of 9 bytes", with_frame_field(0, wide(9))),
        ("frame flags of 9 bytes", with_frame_field(1, wide(9))),
        (
            "an execution gas limit of 9 bytes",
            with_limits(&[wide(9), zero.clone()]),
        ),
        (
            "a state gas limit of 9 bytes",
            with_limits(&[zero.clone(), wide(9)]),
        ),
        ("a frame value of 33 bytes", with_frame_field(4, wide(33))),
        (
            "a value of 33 bytes in the first frame",
            with_field(4, rlp_list(&[frame_with(4, wide(33)), first_frame.clone()])),
        ),
        (
            "a maximum fee of 17 bytes",
            with_field(5, rlp_list(&[wide(17), zero.clone()])),
        ),
        (
            "a priority fee of 17 bytes",
            with_field(5, rlp_list(&[zero.clone(), wide(17)])),
        ),
    ];
    let otherwise_wrong = [
        ("nothing after the chain id", encoded(&fields[..1])),
        ("nothing after the nonce keys", encoded(&fields[..2])),
        ("no frames", encoded(&fields[..4])),
        (
            "a chain id of 33 bytes with a leading zero",
            with_field(0, leading_zero(33)),
        ),
        (
            "a string for the nonce keys",
            with_field(1, string(rlp_list(&[wide(33)]))),
        ),
        ("a nonce key cut short", with_keys(&[cut_short(wide(33))])),
        (
            "a nonce key of 32 bytes with a leading zero",
            with_keys(&[leading_zero(32)]),
        ),
        (
            "a nonce key of 33 bytes with a leading zero",
            with_keys(&[leading_zero(33)]),
        ),
        (
            "a nonce key of 33 bytes in no minimal form",
            with_keys(&[[vec![0xb8, 33], vec![0xff; 33]].concat()]),
        ),
        (
            "a list for a nonce key",
            with_keys(&[rlp_list(&[wide(33)])]),
        ),
        (
            "a nonce of 9 bytes with a leading zero",
            with_field(2, leading_zero(9)),
        ),
        ("a sender of 21 bytes", with_field(3, wide(21))),
        (
            "a string for the frames",
            with_field(4, string(rlp_list(&[frame_with(4, wide(33))]))),
        ),
        (
            "a string for a frame",
            with_frame(string(frame_with(4, wide(33)))),
        ),
        (
            "a frame cut short",
            with_frame(cut_short(first_frame.clone())),
        ),
        (
            "a frame value cut short",
            with_frame(rlp_list(
                &[&frame_fields[..4], &[cut_short(wide(33))]].concat(),
            )),
        ),
        ("a frame without fields", with_frame(rlp_list(&[]))),
        (
            "a frame without limits",
            with_frame(rlp_list(&frame_fields[..3])),
        ),
        (
            "a frame without a value",
            with_frame(rlp_list(&frame_fields[..4])),
        ),
        (
            "a frame without data",
            with_frame(rlp_list(&frame_fields[..5])),
        ),
        ("an empty target", with_frame_field(2, wide(0))),
        ("a target of 19 bytes", with_frame_field(2, wide(19))),
        ("a target of 33 bytes", with_frame_field(2, wide(33))),
        (
            "a target of 19 bytes before a value of 33",
            with_frame(rlp_list(&replaced(
                &replaced(&frame_fields, 2, wide(19)),
                4,
                wide(33),
            ))),
        ),
        (
            "a target of 19 bytes in the frame before a value of 33",
            with_field(
                4,
                rlp_list(&[frame_with(2, wide(19)), frame_with(4, wide(33))]),
            ),
        ),
        ("a string for the limits", with_frame_field(3, wide(9))),
        ("no gas limits", with_limits(&[])),
        (
            "no state gas limit",
            with_limits(std::slice::from_ref(&zero)),
        ),
        (
            "a third gas limit, of 9 bytes",
            with_limits(&[zero.clone(), zero.clone(), wide(9)]),
        ),
        (
            "a list for the execution gas limit",
            with_limits(&[rlp_list(&[wide(9)]), zero.clone()]),
        ),
        (
            "a frame mode of 9 bytes with a leading zero",
            with_frame_field(0, leading_zero(9)),
        ),
        (
            "frame flags of 9 bytes with a leading zero",
            with_frame_field(1, leading_zero(9)),
        ),
        (
            "an execution gas limit of 9 bytes with a leading zero",
            with_limits(&[leading_zero(9), zero.clone()]),
        ),
        (
            "a state gas limit of 9 bytes with a leading zero",
            with_limits(&[zero.clone(), leading_zero(9)]),
        ),
        (
            "a frame value of 33 bytes with a leading zero",
            with_frame_field(4, leading_zero(33)),
        ),
        (
            "a maximum fee of 17 bytes with a leading zero",
            with_field(5, rlp_list(&[leading_zero(17), zero.clone()])),
        ),
        (
            "a priority fee of 17 bytes with a leading zero",
            with_field(5, rlp_list(&[zero.clone(), leading_zero(17)])),
        ),
        ("no fees", with_field(5, rlp_list(&[]))),
        (
            "a versioned hash of 33 bytes",
            with_field(6, rlp_list(&[wide(33)])),
        ),
    ];
    too_wide
        .map(|(fault, bytes)| (fault, bytes, true))
        .into_iter()
        .chain(otherwise_wrong.map(|(fault, bytes)| (fault, bytes, false)))
        .collect()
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
    let tx = get_tx_from_test_case(test_case, decode_txbytes(test_case))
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
