//! The rollup store persists `ProverInputData` as rkyv bytes in the
//! `batch_prover_input` table and reads them back after a restart, so an rkyv
//! bump in `Cargo.lock`, or a change to a type the archive holds, must keep old
//! rows readable.
//!
//! `fixtures/rollup_store/prover_inputs_rkyv_0_8_15.sqlite` is a rollup store
//! written by rkyv 0.8.15 (the version before the cargo-deny bump to 0.8.18)
//! through `store_prover_input_by_batch_and_version`. It holds two batches:
//!
//! - a real Hoodi block and its execution witness (EIP-1559 and blob txs, a
//!   full state witness with storage tries and contract code);
//! - a synthetic L2 batch with an L2 deposit (privileged tx) and every other
//!   L2 tx type: legacy, EIP-2930, EIP-1559, EIP-7702 and fee-token.
//!
//! The test reads them back through the SQL store and checks what they
//! decode to, against values fixed in this file rather than an encoding hash:
//! a reader that decodes old rows correctly passes even if the encoding of new
//! rows changes. To regenerate the archive for a future rkyv version, check
//! out the old lockfile and run the ignored `write_prover_input_archive` test
//! with `ETHREX_WRITE_PROVER_INPUT_ARCHIVE=<path>`.
//!
//! That archive also predates the 256-bit fee caps of type 2, 3 and 4 transactions, so it
//! holds the layout with `u64` ones. `prover_inputs_u256_fee_caps.sqlite` holds the same two
//! batches in the layout that replaced it, with a fee cap above 2^64 in the L2 batch. When
//! the layout changes again, add an archive for the new one and keep these: a node serves
//! the rows its previous version wrote to that version's prover.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use bytes::Bytes;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, RpcExecutionWitness, decode_witness_headers,
};
use ethrex_common::types::fee_config::{FeeConfig, L1FeeConfig, OperatorFeeConfig};
use ethrex_common::types::{
    AuthorizationTuple, Block, BlockBody, BlockHeader, ChainConfig, EIP1559Transaction,
    EIP2930Transaction, EIP7702Transaction, FeeTokenTransaction, Genesis, LegacyTransaction,
    PrivilegedL2Transaction, Transaction, TxKind, compute_transactions_root,
    compute_withdrawals_root,
};
use ethrex_common::{Address, H160, H256, NativeCrypto, U256};
use ethrex_l2_common::prover::ProverInputData;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};
use ethrex_trie::Trie;

const ARCHIVE: &str = "fixtures/rollup_store/prover_inputs_rkyv_0_8_15.sqlite";
const U256_FEE_CAPS_ARCHIVE: &str = "fixtures/rollup_store/prover_inputs_u256_fee_caps.sqlite";
const PROVER_VERSION: &str = "rkyv-0.8.15";
const U256_FEE_CAPS_VERSION: &str = "u256-fee-caps";
const HOODI_BATCH: u64 = 1;
const L2_BATCH: u64 = 2;

// What the Hoodi row must decode to. Fixed here, not derived from the fixture
// or genesis files, so an edit to those cannot hide a broken read.
const HOODI_BLOCK_NUMBER: u64 = 1_265_656;
const HOODI_CHAIN_ID: u64 = 560_048;
const HOODI_BLOCK_HASH: &str = "0xac77c202b2b33da757f785a4c240333c7d148bc2558f19c483e42fe3ca1ce6db";
const HOODI_TX_COUNT: usize = 11;
const HOODI_CODE_COUNT: usize = 22;
const HOODI_STORAGE_TRIE_COUNT: usize = 26;

const L2_CHAIN_ID: u64 = 1729;
/// The fee cap of the EIP-1559 transaction in the archive with `u64` fee caps.
const U64_FEE_CAP: U256 = U256([20, 0, 0, 0]);
/// The same in the archive with 256-bit ones: 2^64 + 0x1234, so its high limbs are not all zero.
const WIDE_FEE_CAP: U256 = U256([0x1234, 1, 0, 0]);

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn h256(s: &str) -> H256 {
    H256::from_str(s).unwrap()
}

/// Fee configs with every option both set and unset.
fn fee_configs() -> Vec<FeeConfig> {
    vec![
        FeeConfig {
            base_fee_vault: Some(H160::repeat_byte(0x33)),
            operator_fee_config: Some(OperatorFeeConfig {
                operator_fee_vault: H160::repeat_byte(0x44),
                operator_fee_per_gas: 5,
            }),
            l1_fee_config: Some(L1FeeConfig {
                l1_fee_vault: H160::repeat_byte(0x55),
                l1_fee_per_blob_gas: 6,
            }),
        },
        FeeConfig {
            base_fee_vault: None,
            operator_fee_config: None,
            l1_fee_config: None,
        },
    ]
}

/// The Hoodi block and witness from `fixtures/cache/rpc_prover`. Only used to
/// write rows; the checks on the archive do not depend on these files.
fn hoodi_input() -> ProverInputData {
    let root = workspace_root();
    // The ethrex-replay cache format: `{ blocks, witness, network }`.
    let mut cache: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("fixtures/cache/rpc_prover/cache_hoodi_1265656.json"))
            .expect("read the Hoodi cache fixture"),
    )
    .expect("parse the Hoodi cache fixture");
    let blocks: Vec<Block> =
        serde_json::from_value(cache["blocks"].take()).expect("parse the fixture blocks");
    let witness: RpcExecutionWitness =
        serde_json::from_value(cache["witness"].take()).expect("parse the fixture witness");
    let genesis: Genesis = serde_json::from_slice(
        &std::fs::read(root.join("cmd/ethrex/networks/hoodi/genesis.json"))
            .expect("read the Hoodi genesis"),
    )
    .expect("parse the Hoodi genesis");

    let first_block_number = blocks.iter().map(|b| b.header.number).min().unwrap();
    let headers = decode_witness_headers(&witness.headers).expect("decode witness headers");
    let execution_witness = witness
        .into_execution_witness(genesis.config, first_block_number, &headers, &NativeCrypto)
        .expect("build the execution witness");

    ProverInputData {
        blocks,
        execution_witness,
        elasticity_multiplier: 2,
        blob_commitment: [0x11; 48],
        blob_proof: [0x22; 48],
        fee_configs: fee_configs(),
    }
}

/// An L2 batch built in code: one block holding a deposit and every other L2
/// transaction type, with a small state witness (embedded trie nodes, a
/// storage trie, contract code and the parent header). `fee_cap` is the EIP-1559
/// transaction's.
fn l2_deposit_batch(fee_cap: U256) -> ProverInputData {
    let alice = H160::repeat_byte(0xa1);
    let bob = H160::repeat_byte(0xb0);
    let bridge = Address::from_str("0x000000000000000000000000000000000000ffff").unwrap();
    let sig = |n: u64| {
        (
            U256::from(n % 2),
            U256::from(n * 1_000 + 1),
            U256::from(n * 1_000 + 2),
        )
    };

    let (y, r, s) = sig(1);
    let legacy = Transaction::LegacyTransaction(LegacyTransaction {
        nonce: 1,
        gas_price: U256::from(10),
        gas: 21_000,
        to: TxKind::Call(bob),
        value: U256::from(1),
        data: Bytes::new(),
        v: U256::from(L2_CHAIN_ID * 2 + 35) + y,
        r,
        s,
        ..Default::default()
    });
    let (y, r, s) = sig(2);
    let eip2930 = Transaction::EIP2930Transaction(EIP2930Transaction {
        chain_id: L2_CHAIN_ID,
        nonce: 2,
        gas_price: U256::from(11),
        gas_limit: 50_000,
        to: TxKind::Call(bob),
        value: U256::from(2),
        data: Bytes::from_static(&[0xde, 0xad]),
        access_list: vec![(bob, vec![H256::repeat_byte(0x01), H256::repeat_byte(0x02)])],
        signature_y_parity: y,
        signature_r: r,
        signature_s: s,
        ..Default::default()
    });
    let (y, r, s) = sig(3);
    let eip1559 = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: L2_CHAIN_ID,
        nonce: 3,
        max_priority_fee_per_gas: U256::from(1u64),
        max_fee_per_gas: fee_cap,
        gas_limit: 100_000,
        to: TxKind::Create,
        value: U256::zero(),
        data: Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]),
        access_list: vec![],
        signature_y_parity: y,
        signature_r: r,
        signature_s: s,
        ..Default::default()
    });
    let (y, r, s) = sig(4);
    let eip7702 = Transaction::EIP7702Transaction(EIP7702Transaction {
        chain_id: L2_CHAIN_ID,
        nonce: 4,
        max_priority_fee_per_gas: U256::from(1u64),
        max_fee_per_gas: U256::from(20u64),
        gas_limit: 80_000,
        to: alice,
        value: U256::zero(),
        data: Bytes::from_static(&[0x01]),
        access_list: vec![(alice, vec![])],
        authorization_list: vec![AuthorizationTuple {
            chain_id: U256::from(L2_CHAIN_ID),
            address: H160::repeat_byte(0xde),
            nonce: 9,
            y_parity: U256::one(),
            r_signature: U256::from(77),
            s_signature: U256::from(78),
        }],
        signature_y_parity: y,
        signature_r: r,
        signature_s: s,
        ..Default::default()
    });
    let deposit = Transaction::PrivilegedL2Transaction(PrivilegedL2Transaction {
        chain_id: L2_CHAIN_ID,
        nonce: 0,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: 0,
        gas_limit: 21_000_000,
        to: TxKind::Call(alice),
        value: U256::from(10).pow(U256::from(18)),
        data: Bytes::from_static(&[0xca, 0xfe]),
        access_list: vec![],
        from: bridge,
        ..Default::default()
    });
    let (y, r, s) = sig(5);
    let fee_token = Transaction::FeeTokenTransaction(FeeTokenTransaction {
        chain_id: L2_CHAIN_ID,
        nonce: 5,
        max_priority_fee_per_gas: 2,
        max_fee_per_gas: 30,
        gas_limit: 90_000,
        to: TxKind::Call(bob),
        value: U256::from(3),
        data: Bytes::new(),
        access_list: vec![],
        fee_token: H160::repeat_byte(0xfe),
        signature_y_parity: y,
        signature_r: r,
        signature_s: s,
        ..Default::default()
    });
    let transactions = vec![deposit, legacy, eip2930, eip1559, eip7702, fee_token];

    // A state trie whose root embeds its children, and one storage trie.
    let mut state = Trie::new_temp();
    for i in 0u8..16 {
        state
            .insert(vec![i; 32], vec![0x80 + i; (i as usize % 3) + 1])
            .unwrap();
    }
    let mut storage = Trie::new_temp();
    storage.insert(vec![0x01; 32], vec![0x2a]).unwrap();
    storage.insert(vec![0x02; 32], vec![0x2b]).unwrap();
    let state_root_node = (*state.root_node().unwrap().unwrap()).clone();
    let storage_root_node = (*storage.root_node().unwrap().unwrap()).clone();

    let chain_config = ChainConfig {
        chain_id: L2_CHAIN_ID,
        ..Default::default()
    };
    let parent = BlockHeader {
        number: 41,
        state_root: state.hash_no_commit(&NativeCrypto),
        gas_limit: 30_000_000,
        timestamp: 1_700_000_000,
        base_fee_per_gas: Some(7),
        ..Default::default()
    };
    let header = BlockHeader {
        parent_hash: parent.hash(),
        coinbase: H160::repeat_byte(0xc0),
        state_root: H256::repeat_byte(0x5e),
        transactions_root: compute_transactions_root(&transactions, &NativeCrypto),
        number: 42,
        gas_limit: 30_000_000,
        gas_used: 1_234_567,
        timestamp: 1_700_000_012,
        extra_data: Bytes::from_static(b"ethrex"),
        base_fee_per_gas: Some(7),
        ..Default::default()
    };

    ProverInputData {
        blocks: vec![Block::new(
            header,
            BlockBody {
                transactions,
                ommers: vec![],
                withdrawals: None,
            },
        )],
        execution_witness: ExecutionWitness {
            codes: vec![vec![0x60, 0x00, 0x56], vec![0xfe; 40]],
            block_headers_bytes: vec![parent.encode_to_vec()],
            first_block_number: 42,
            chain_config,
            state_trie_root: Some(state_root_node),
            storage_trie_roots: [(H256::repeat_byte(0x99), storage_root_node)].into(),
        },
        elasticity_multiplier: 2,
        blob_commitment: [0x33; 48],
        blob_proof: [0x44; 48],
        fee_configs: fee_configs(),
    }
}

fn assert_fee_configs(got: &[FeeConfig]) {
    let want = fee_configs();
    assert_eq!(got.len(), want.len());
    for (got, want) in got.iter().zip(&want) {
        assert_eq!(got.base_fee_vault, want.base_fee_vault);
        assert_eq!(
            got.operator_fee_config
                .map(|c| (c.operator_fee_vault, c.operator_fee_per_gas)),
            want.operator_fee_config
                .map(|c| (c.operator_fee_vault, c.operator_fee_per_gas)),
        );
        assert_eq!(
            got.l1_fee_config
                .map(|c| (c.l1_fee_vault, c.l1_fee_per_blob_gas)),
            want.l1_fee_config
                .map(|c| (c.l1_fee_vault, c.l1_fee_per_blob_gas)),
        );
    }
}

/// Checks a decoded Hoodi row against constants and against the commitments
/// it carries: the block hash, the transactions and withdrawals roots in its
/// header, and the parent's state root for the witness's state trie.
fn assert_hoodi(input: &ProverInputData) {
    let [block] = input.blocks.as_slice() else {
        panic!("expected one Hoodi block, got {}", input.blocks.len());
    };
    assert_eq!(block.header.number, HOODI_BLOCK_NUMBER);
    assert_eq!(block.hash(), h256(HOODI_BLOCK_HASH));
    assert_eq!(block.body.transactions.len(), HOODI_TX_COUNT);
    assert_eq!(
        compute_transactions_root(&block.body.transactions, &NativeCrypto),
        block.header.transactions_root,
        "decoded transactions do not match the header"
    );
    if let Some(withdrawals) = &block.body.withdrawals {
        assert_eq!(
            Some(compute_withdrawals_root(withdrawals, &NativeCrypto)),
            block.header.withdrawals_root
        );
    }

    let witness = &input.execution_witness;
    assert_eq!(witness.first_block_number, HOODI_BLOCK_NUMBER);
    assert_eq!(witness.chain_config.chain_id, HOODI_CHAIN_ID);
    // Written as an `Option<u128>`, so a change to the field's archived size would misread
    // it and the fields after it.
    assert_eq!(
        witness.chain_config.terminal_total_difficulty,
        Some(U256::zero())
    );
    assert!(witness.chain_config.terminal_total_difficulty_passed);
    assert_eq!(
        witness.chain_config.deposit_contract_address,
        Address::from_str("0x00000000219ab540356cbb839cbe05303d7705fa").unwrap()
    );
    let headers = decode_witness_headers(&witness.block_headers_bytes).unwrap();
    let parent = headers
        .iter()
        .find(|h| h.number == HOODI_BLOCK_NUMBER - 1)
        .expect("the witness should carry the parent header");
    assert_eq!(parent.hash(), block.header.parent_hash);
    let state_root = witness
        .state_trie_root
        .as_ref()
        .expect("the witness should carry the state trie")
        .compute_hash(&NativeCrypto)
        .finalize(&NativeCrypto);
    assert_eq!(
        state_root, parent.state_root,
        "decoded state trie does not match"
    );
    assert_eq!(witness.codes.len(), HOODI_CODE_COUNT);
    assert!(witness.codes.iter().all(|c| !c.is_empty()));
    assert_eq!(witness.storage_trie_roots.len(), HOODI_STORAGE_TRIE_COUNT);

    assert_eq!(input.elasticity_multiplier, 2);
    assert_eq!(input.blob_commitment, [0x11; 48]);
    assert_eq!(input.blob_proof, [0x22; 48]);
    assert_fee_configs(&input.fee_configs);
}

/// Checks a decoded L2 row field by field against `l2_deposit_batch(fee_cap)`.
fn assert_l2_batch(input: &ProverInputData, fee_cap: U256) {
    let want = l2_deposit_batch(fee_cap);
    assert_eq!(input.blocks, want.blocks);
    let deposit = input.blocks[0].body.transactions.first().unwrap();
    let Transaction::PrivilegedL2Transaction(deposit) = deposit else {
        panic!("the first transaction should be the deposit, got {deposit:?}");
    };
    assert_eq!(
        deposit.from,
        Address::from_str("0x000000000000000000000000000000000000ffff").unwrap()
    );
    assert_eq!(deposit.to, TxKind::Call(H160::repeat_byte(0xa1)));
    assert_eq!(deposit.value, U256::from(10).pow(U256::from(18)));

    let (got, want_w) = (&input.execution_witness, &want.execution_witness);
    assert_eq!(got.codes, want_w.codes);
    assert_eq!(got.block_headers_bytes, want_w.block_headers_bytes);
    assert_eq!(got.first_block_number, want_w.first_block_number);
    assert_eq!(got.chain_config, want_w.chain_config);
    assert_eq!(got.state_trie_root, want_w.state_trie_root);
    assert_eq!(got.storage_trie_roots, want_w.storage_trie_roots);
    assert_eq!(input.elasticity_multiplier, want.elasticity_multiplier);
    assert_eq!(input.blob_commitment, want.blob_commitment);
    assert_eq!(input.blob_proof, want.blob_proof);
    assert_fee_configs(&input.fee_configs);
}

fn open(path: &Path) -> StoreRollup {
    StoreRollup::new(path, EngineTypeRollup::SQL).expect("open the SQL rollup store")
}

async fn read(store: &StoreRollup, version: &str, batch: u64) -> ProverInputData {
    store
        .get_prover_input_by_batch_and_version(batch, version)
        .await
        .expect("read the prover input")
        .unwrap_or_else(|| panic!("batch {batch} should be stored"))
}

/// Opens a copy of an archive: opening the store may write to the file.
fn open_archive(archive: &str, tmp: &tempfile::TempDir) -> StoreRollup {
    let path = tmp.path().join("rollup.db");
    std::fs::copy(workspace_root().join(archive), &path).expect("copy the archive");
    open(&path)
}

/// Rows written by rkyv 0.8.15 decode, through the SQL store, to what was
/// written.
#[tokio::test]
async fn prover_inputs_written_by_rkyv_0_8_15_still_decode() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_archive(ARCHIVE, &tmp);
    assert_hoodi(&read(&store, PROVER_VERSION, HOODI_BATCH).await);
    assert_l2_batch(&read(&store, PROVER_VERSION, L2_BATCH).await, U64_FEE_CAP);
}

/// Rows with 256-bit fee caps decode, through the SQL store, to what was written.
#[tokio::test]
async fn prover_inputs_with_u256_fee_caps_still_decode() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_archive(U256_FEE_CAPS_ARCHIVE, &tmp);
    assert_hoodi(&read(&store, U256_FEE_CAPS_VERSION, HOODI_BATCH).await);
    assert_l2_batch(
        &read(&store, U256_FEE_CAPS_VERSION, L2_BATCH).await,
        WIDE_FEE_CAP,
    );
}

/// The coordinator sends inputs as JSON, and the prover that needs a row with `u64` fee
/// caps parses them as `u64`: they must be sent as the quantities that version sent.
#[tokio::test]
async fn prover_inputs_with_u64_fee_caps_are_sent_as_u64_quantities() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_archive(ARCHIVE, &tmp);
    let sent = serde_json::to_value(read(&store, PROVER_VERSION, L2_BATCH).await).unwrap();
    let txs = sent["blocks"][0]["body"]["transactions"]
        .as_array()
        .expect("the batch's transactions");
    let fee_caps = |r#type: &str| {
        let tx = txs.iter().find(|tx| tx["type"] == r#type).unwrap();
        (
            tx["maxPriorityFeePerGas"].clone(),
            tx["maxFeePerGas"].clone(),
        )
    };
    let expected = (serde_json::json!("0x1"), serde_json::json!("0x14"));
    assert_eq!(fee_caps("0x2"), expected);
    assert_eq!(fee_caps("0x4"), expected);
}

/// Rows written by the current build survive a store restart.
#[tokio::test]
async fn prover_inputs_survive_a_store_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollup.db");
    write_rows(&path).await;

    // Reopen, as a node does after a restart.
    let store = open(&path);
    assert_hoodi(&read(&store, U256_FEE_CAPS_VERSION, HOODI_BATCH).await);
    assert_l2_batch(
        &read(&store, U256_FEE_CAPS_VERSION, L2_BATCH).await,
        WIDE_FEE_CAP,
    );
}

async fn write_rows(path: &Path) {
    let store = open(path);
    store
        .store_prover_input_by_batch_and_version(HOODI_BATCH, U256_FEE_CAPS_VERSION, hoodi_input())
        .await
        .unwrap();
    store
        .store_prover_input_by_batch_and_version(
            L2_BATCH,
            U256_FEE_CAPS_VERSION,
            l2_deposit_batch(WIDE_FEE_CAP),
        )
        .await
        .unwrap();
}

/// Writes an archive in the current layout, as `prover_inputs_with_u256_fee_caps_still_decode`
/// reads. Run it on the lockfile whose rkyv the archive should capture.
#[tokio::test]
#[ignore = "writes the fixture archive; see the module docs"]
async fn write_prover_input_archive() {
    let path = std::env::var_os("ETHREX_WRITE_PROVER_INPUT_ARCHIVE")
        .map(PathBuf::from)
        .expect("set ETHREX_WRITE_PROVER_INPUT_ARCHIVE to the output path");
    assert!(!path.exists(), "refusing to overwrite {}", path.display());
    write_rows(&path).await;
}
