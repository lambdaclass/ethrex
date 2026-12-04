//! The rollup store persists `ProverInputData` as rkyv bytes in the
//! `batch_prover_input` table and reads them back after a restart. Bumping rkyv
//! in `Cargo.lock` must not strand those rows, so this pins the encoding of a
//! real Hoodi block and witness to the bytes an earlier rkyv produced, and
//! checks that a stored row survives a store restart.
//!
//! Manual cross-version check: run this test once on the old lockfile with
//! `ETHREX_PROVER_INPUT_COMPAT_DB=/some/path.db`, then again on the new one with
//! the same path. The second run finds the row the old build wrote and decodes
//! it with the new rkyv instead of writing its own.

use std::path::{Path, PathBuf};

use ethrex_common::H160;
use ethrex_common::NativeCrypto;
use ethrex_common::types::block_execution_witness::{RpcExecutionWitness, decode_witness_headers};
use ethrex_common::types::fee_config::{FeeConfig, L1FeeConfig, OperatorFeeConfig};
use ethrex_common::types::{Block, Genesis};
use ethrex_common::utils::keccak;
use ethrex_l2_common::prover::ProverInputData;
use ethrex_storage_rollup::{EngineTypeRollup, StoreRollup};
use rkyv::rancor::Error;

/// keccak256 of the rkyv encoding of `fixture_input()`, as written by rkyv
/// 0.8.15 (the version in Cargo.lock before the cargo-deny bump to 0.8.18).
/// If an rkyv bump changes this, rows already stored by running nodes may no
/// longer decode: treat that as a storage migration, not a hash to update.
const PINNED_ENCODING_HASH: &str =
    "0x3606509cdd9d28d99df7ad81b43c943c2774cb2cfc939ca926ba63f247f266d3";

const BATCH: u64 = 7;
const PROVER_VERSION: &str = "compat-test";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// A prover input built from the in-repo Hoodi block and witness, with every
/// optional fee field set so their encodings are covered too.
fn fixture_input() -> ProverInputData {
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
    assert!(
        execution_witness.state_trie_root.is_some() && !execution_witness.codes.is_empty(),
        "the fixture should exercise the trie and code encodings"
    );

    ProverInputData {
        blocks,
        execution_witness,
        elasticity_multiplier: 2,
        blob_commitment: [0x11; 48],
        blob_proof: [0x22; 48],
        fee_configs: vec![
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
        ],
    }
}

fn encode(input: &ProverInputData) -> Vec<u8> {
    rkyv::to_bytes::<Error>(input)
        .expect("rkyv encode")
        .to_vec()
}

fn open(path: &Path) -> StoreRollup {
    StoreRollup::new(path, EngineTypeRollup::SQL).expect("open the SQL rollup store")
}

#[tokio::test]
async fn persisted_prover_input_survives_rkyv_bump_and_restart() {
    let input = fixture_input();
    let bytes = encode(&input);

    let tmp = tempfile::tempdir().unwrap();
    let path = std::env::var_os("ETHREX_PROVER_INPUT_COMPAT_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| tmp.path().join("rollup.db"));

    {
        let store = open(&path);
        match store
            .get_prover_input_by_batch_and_version(BATCH, PROVER_VERSION)
            .await
            .unwrap()
        {
            // Written by another build (see the module docs): it must decode and
            // be the same input.
            Some(stored) => assert_eq!(encode(&stored), bytes, "row from an older build differs"),
            None => store
                .store_prover_input_by_batch_and_version(BATCH, PROVER_VERSION, input)
                .await
                .unwrap(),
        }
    }

    // Reopen, as a node does after a restart.
    let store = open(&path);
    let stored = store
        .get_prover_input_by_batch_and_version(BATCH, PROVER_VERSION)
        .await
        .unwrap()
        .expect("the row should survive a restart");
    assert_eq!(encode(&stored), bytes);

    // Checked last so that a manual cross-version run still writes its row.
    let hash = format!("{:#x}", keccak(&bytes));
    assert_eq!(
        hash, PINNED_ENCODING_HASH,
        "the rkyv encoding of ProverInputData changed; rows stored by older builds may not decode"
    );
}
