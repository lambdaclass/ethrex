//! A chain run whole and in eras: the reference store that ran every block, and eras of it
//! run on their own (see `ethrex_archive::era_parallel`).

use std::{collections::BTreeMap, path::Path, sync::Arc};

use bytes::Bytes;
use ethrex_archive::{
    ArchiveMode, HistorySchema, RocksDbArchiveStore,
    era_parallel::{EraDirs, EraDoneManifest, bootstrap_era, export_checkpoint, run_era_blocks},
};
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H160, H256, U256,
    evm::calculate_create_address,
    types::{Block, BlockBody, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, TxKind},
};
use ethrex_storage::{EngineType, Store, StoreConfig};

use super::{Tracked, extend_chain, load_genesis, sign, snapshot};

/// Main-store and archive block caches for these tests.
const TEST_BLOCK_CACHE: usize = 64 * 1024 * 1024;

/// `SSTORE(calldata[0..32], calldata[32..64])`.
const STORE_CODE: [u8; 8] = [0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00];
pub const STORE_CONTRACT: Address = H160([0x5e; 20]);
/// `SSTORE(0, BLOCKHASH(calldata[0..32]))`.
const BLOCKHASH_CODE: [u8; 8] = [0x60, 0x00, 0x35, 0x40, 0x60, 0x00, 0x55, 0x00];
pub const BLOCKHASH_CONTRACT: Address = H160([0xb4; 20]);
pub const RECIPIENT: Address = H160([0x7e; 20]);

/// The chain's last block.
pub const HEAD: u64 = 24;
/// The block that reads an earlier block's hash, and the block it reads.
pub const READS_BACK: u64 = 13;
pub const READ_BACK: u64 = 7;

fn word(n: u64) -> [u8; 32] {
    H256::from_low_u64_be(n).0
}

fn store_call(key: u64, value: u64) -> Bytes {
    Bytes::from([word(key), word(value)].concat())
}

/// Init code that deploys `STORE_CODE`.
fn deploy_code() -> Bytes {
    let mut code = vec![
        0x60, 0x08, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x08, 0x60, 0x00, 0xf3,
    ];
    code.extend_from_slice(&STORE_CODE);
    Bytes::from(code)
}

/// The transaction block `n` carries, if any: storage written, cleared and rewritten, value
/// transferred, a contract deployed, and a read of an earlier block's hash.
fn transaction_for(n: u64) -> Option<(TxKind, u64, Bytes)> {
    match n {
        1 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(1, 0x11))),
        2 => Some((TxKind::Call(RECIPIENT), 1_000_000, Bytes::new())),
        3 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(2, 0x22))),
        4 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(1, 0))),
        5 => Some((TxKind::Create, 0, deploy_code())),
        9 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(3, 0x33))),
        READS_BACK => Some((
            TxKind::Call(BLOCKHASH_CONTRACT),
            0,
            Bytes::from(word(READ_BACK).to_vec()),
        )),
        15 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(2, 0))),
        17 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(1, 0x77))),
        18 => Some((TxKind::Call(RECIPIENT), 2_000_000, Bytes::new())),
        _ => None,
    }
}

/// The test genesis with `sender` funded and the two contracts deployed.
pub fn genesis(sender: Address) -> Genesis {
    let mut genesis = load_genesis();
    genesis.alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10).pow(U256::from(20)),
            code: Bytes::new(),
            storage: Default::default(),
            nonce: 0,
        },
    );
    for (address, code) in [
        (STORE_CONTRACT, STORE_CODE),
        (BLOCKHASH_CONTRACT, BLOCKHASH_CODE),
    ] {
        genesis.alloc.insert(
            address,
            GenesisAccount {
                balance: U256::zero(),
                code: Bytes::from(code.to_vec()),
                storage: BTreeMap::new(),
                nonce: 1,
            },
        );
    }
    genesis
}

/// What the tests read back at every block.
pub fn tracked(sender: Address) -> Tracked {
    Tracked {
        accounts: vec![
            sender,
            RECIPIENT,
            STORE_CONTRACT,
            BLOCKHASH_CONTRACT,
            // The fifth transaction deploys it.
            calculate_create_address(sender, 4),
        ],
        slots: (1..=3)
            .map(|slot| (STORE_CONTRACT, H256::from_low_u64_be(slot)))
            .chain([(BLOCKHASH_CONTRACT, H256::zero())])
            .collect(),
    }
}

/// The directories of the era in `dir`, as [`era_node`] lays them out.
pub fn era_dirs(dir: &Path) -> EraDirs {
    EraDirs {
        db: dir.join("db"),
        archive: dir.join("archive"),
        manifest: dir.to_path_buf(),
    }
}

/// A main store at `dir/db` with an archive in `mode` (with `stride` for a sparse one) at
/// `dir/archive`: on `genesis`, flat key-values generated, or empty with `genesis`'s chain
/// configuration only, for an era from a checkpoint.
pub async fn era_node(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
    genesis: &Genesis,
    from_genesis: bool,
) -> (Store, Arc<RocksDbArchiveStore>) {
    era_node_in(
        dir,
        mode,
        stride,
        genesis,
        from_genesis,
        HistorySchema::CURRENT,
    )
    .await
}

/// [`era_node`] with an archive in the history key layout `schema`.
pub async fn era_node_in(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
    genesis: &Genesis,
    from_genesis: bool,
    schema: HistorySchema,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_schema(
            dir.join("archive"),
            mode,
            TEST_BLOCK_CACHE,
            stride,
            schema,
        )
        .expect("open archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let mut store = Store::new_with_config(dir.join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    if from_genesis {
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("add genesis state");
        super::wait_for_flat_key_values(&store).await;
    } else {
        store
            .set_chain_config(&genesis.config)
            .await
            .expect("set chain configuration");
    }
    (store, archive)
}

/// Builds and executes the chain on `store`, one block at a time, each made canonical.
/// Returns its headers, the genesis first, and its blocks.
pub async fn build_reference(
    store: &Store,
    chain_id: u64,
    key: &secp256k1::SecretKey,
) -> (Vec<BlockHeader>, Vec<Block>) {
    let blockchain = Blockchain::default_with_store(store.clone());
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis header");
    let mut headers = vec![genesis];
    let mut blocks = Vec::new();
    let mut nonce = 0;
    for n in 1..=HEAD {
        if let Some((to, value, data)) = transaction_for(n) {
            let tx = sign(
                EIP1559Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                    max_fee_per_gas: U256::from(10_000_000_000u64),
                    gas_limit: 300_000,
                    to,
                    value: U256::from(value),
                    data,
                    ..Default::default()
                },
                key,
            );
            nonce += 1;
            blockchain
                .add_transaction_to_pool(tx)
                .await
                .expect("transaction enters the pool");
        }
        let parent = headers.last().expect("a parent").clone();
        let block = extend_chain(store, &blockchain, &parent, n, 12)
            .pop()
            .expect("block built");
        assert_eq!(
            block.body.transactions.len(),
            usize::from(transaction_for(n).is_some()),
            "block {n} carries its transaction"
        );
        store
            .forkchoice_update(vec![], n, block.hash(), None, None)
            .await
            .expect("make the block canonical");
        headers.push(block.header.clone());
        blocks.push(block);
    }
    (headers, blocks)
}

/// Runs the era of the blocks after `start` up to `end` in `dir`, from genesis when `start` is
/// 0 and otherwise from a checkpoint of block `start` exported from `reference` with the
/// ancestors its blocks read, then shuts its store down, so its databases can be opened again.
/// Returns its manifest.
#[allow(clippy::too_many_arguments)]
pub async fn run_era(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
    genesis: &Genesis,
    reference: &Store,
    headers: &[BlockHeader],
    blocks: &[Block],
    range: (u64, u64),
) -> EraDoneManifest {
    run_era_in(
        dir,
        mode,
        stride,
        genesis,
        reference,
        headers,
        blocks,
        range,
        HistorySchema::CURRENT,
    )
    .await
}

/// [`run_era`] with an archive in the history key layout `schema`.
#[allow(clippy::too_many_arguments)]
pub async fn run_era_in(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
    genesis: &Genesis,
    reference: &Store,
    headers: &[BlockHeader],
    blocks: &[Block],
    (start, end): (u64, u64),
    schema: HistorySchema,
) -> EraDoneManifest {
    let (store, archive) = era_node_in(dir, mode, stride, genesis, start == 0, schema).await;
    if start > 0 {
        let checkpoint = dir.join("checkpoint");
        export_checkpoint(reference, start, &checkpoint).expect("export the checkpoint");
        let ancestors = &headers[start.saturating_sub(255) as usize..start as usize];
        let mut bodies = Vec::new();
        for number in start.saturating_sub(6)..=start {
            let body: BlockBody = reference
                .get_block_body(number)
                .await
                .expect("read body")
                .expect("body held");
            bodies.push((headers[number as usize].hash(), body));
        }
        bootstrap_era(
            &store,
            &checkpoint,
            &headers[start as usize],
            ancestors,
            &bodies,
        )
        .await
        .expect("start the era");
    }
    let blockchain = Blockchain::default_with_store(store.clone());
    let done = run_era_blocks(
        &store,
        &blockchain,
        blocks[start as usize..end as usize].to_vec(),
        Some(&archive),
        dir,
    )
    .await
    .expect("run the era");
    drop(blockchain);
    store.shutdown().await.expect("shut the era's store down");
    drop(store);
    drop(archive);
    done
}

/// Asserts `store` serves every block of `numbers` as `reference` does.
pub fn assert_serves_as_reference(
    store: &Store,
    reference: &Store,
    headers: &[BlockHeader],
    numbers: std::ops::RangeInclusive<u64>,
    tracked: &Tracked,
) {
    for number in numbers {
        let header = &headers[number as usize];
        let read = |store: &Store| {
            let view = store
                .state_view_at(number, header.state_root)
                .expect("open state")
                .unwrap_or_else(|| panic!("block {number}'s state is served"));
            snapshot(&view, tracked)
        };
        assert_eq!(read(store), read(reference), "block {number}");
    }
}
