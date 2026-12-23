//! A supplied BAL over the item cap must not drive the block pipeline. The cap is
//! EIP-7928's `gas_limit / BAL_ITEM_COST`, plus EIP-8483's `BAL_SYSTEM_ITEMS` from
//! Hegota on. Everything the pipeline builds from a supplied BAL (trie updates,
//! prefetches, the warmer, the parallel executor's indices) scales with the BAL's size
//! rather than with gas, so such a block runs on the sequential path, which rebuilds the
//! BAL from execution and rejects the block by its hash.
//!
//! The BALs below pad a valid block's BAL with accounts that were never accessed and
//! commit the header to the padded BAL, so the only thing that differs between the
//! cases is the item count. The parallel path reports the unaccessed account; the
//! sequential path reports the hash mismatch. Which error comes back shows which path
//! the BAL drove.

use std::{fs::File, io::BufReader, path::PathBuf, sync::Arc};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    error::{ChainError, InvalidBlockError},
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    H160, H256,
    constants::{BAL_ITEM_COST, BAL_SYSTEM_ITEMS},
    types::{
        Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
        block_access_list::{AccountChanges, BlockAccessList},
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};

/// Every fork through Amsterdam active at genesis.
const AMSTERDAM_GENESIS: &str = "l1-bal.json";
/// Every fork through Hegota active at genesis.
const HEGOTA_GENESIS: &str = "l1-hegota.json";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

async fn setup_store(genesis: &str) -> Store {
    let file = File::open(workspace_root().join("fixtures/genesis").join(genesis))
        .expect("open the genesis file");
    let genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse the genesis file");
    let mut store = Store::new("store.db", EngineType::InMemory).expect("build in-memory store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    store
}

/// A fully valid empty block on top of genesis and the BAL its producer recorded.
async fn build_valid_block(store: &Store) -> (Block, BlockAccessList) {
    let bc = Blockchain::new(store.clone(), BlockchainOptions::default());
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let result = bc.build_payload(payload).unwrap();
    let bal = result
        .block_access_list
        .expect("an Amsterdam or later block must produce a BAL");
    (result.payload, bal)
}

/// Pads `bal` with never-accessed accounts up to `items` items, in ascending address order,
/// and commits `block`'s header to the result.
fn pad_bal(block: &mut Block, bal: &BlockAccessList, items: u64) -> Arc<BlockAccessList> {
    let mut accounts = bal.accounts().to_vec();
    let mut next: u64 = 1 << 40;
    let mut count = bal.item_count();
    while count < items {
        accounts.push(AccountChanges::new(H160::from_low_u64_be(next)));
        next += 1;
        count += 1;
    }
    accounts.sort_by_key(|account| account.address);
    let padded = BlockAccessList::from_accounts(accounts);
    assert_eq!(padded.item_count(), items);
    block.header.block_access_list_hash = Some(padded.compute_hash(&NativeCrypto));
    Arc::new(padded)
}

/// Imports a valid empty block on `genesis` with its BAL padded to the items its gas
/// limit pays for plus `extra_items`, enabling the parallel path.
async fn import_padded(genesis: &str, extra_items: u64) -> Result<(), ChainError> {
    let (mut block, bal) = build_valid_block(&setup_store(genesis).await).await;
    let items = block.header.gas_limit / BAL_ITEM_COST + extra_items;
    let padded = pad_bal(&mut block, &bal, items);
    let bc = Blockchain::new(
        setup_store(genesis).await,
        BlockchainOptions {
            bal_parallel_exec_enabled: true,
            ..Default::default()
        },
    );
    bc.add_block_pipeline_bal(block, Some(padded)).map(|_| ())
}

fn assert_drives_the_parallel_path(result: Result<(), ChainError>) {
    let error = format!("{result:?}");
    assert!(
        error.contains("never accessed during block execution"),
        "a BAL at the cap must drive parallel execution, which reports the unaccessed \
         account, got: {error}"
    );
}

fn assert_runs_the_sequential_path(result: Result<(), ChainError>) {
    assert!(
        matches!(
            result,
            Err(ChainError::InvalidBlock(
                InvalidBlockError::BlockAccessListHashMismatch
            ))
        ),
        "a BAL over the cap must not drive execution: the sequential path rebuilds the BAL \
         and rejects the block by its hash, got: {result:?}"
    );
}

#[tokio::test]
async fn bal_at_the_item_cap_drives_the_parallel_path() {
    assert_drives_the_parallel_path(import_padded(AMSTERDAM_GENESIS, 0).await);
}

#[tokio::test]
async fn bal_over_the_item_cap_runs_the_sequential_path() {
    assert_runs_the_sequential_path(import_padded(AMSTERDAM_GENESIS, 1).await);
}

/// Amsterdam has no allowance for system call items: a BAL at the Hegota cap is over
/// the Amsterdam one.
#[tokio::test]
async fn amsterdam_bal_at_the_hegota_item_cap_runs_the_sequential_path() {
    assert_runs_the_sequential_path(import_padded(AMSTERDAM_GENESIS, BAL_SYSTEM_ITEMS).await);
}

#[tokio::test]
async fn hegota_bal_at_the_item_cap_drives_the_parallel_path() {
    assert_drives_the_parallel_path(import_padded(HEGOTA_GENESIS, BAL_SYSTEM_ITEMS).await);
}

#[tokio::test]
async fn hegota_bal_over_the_item_cap_runs_the_sequential_path() {
    assert_runs_the_sequential_path(import_padded(HEGOTA_GENESIS, BAL_SYSTEM_ITEMS + 1).await);
}
