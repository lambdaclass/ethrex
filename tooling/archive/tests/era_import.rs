//! Two eras of one chain run on their own, one from genesis and one from a checkpoint of the
//! block the first ends at, against a store that ran the whole chain: each era ends at the
//! state the chain has there, `BLOCKHASH` in the second era's first block reads a block from
//! before it, and each era's archive serves the blocks it ran as the whole chain's does.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use bytes::Bytes;
use common::{Tracked, extend_chain, load_genesis, sender_address, sender_key, sign, snapshot};
use ethrex_archive::{
    ArchiveMode, HistorySchema, RocksDbArchiveStore,
    block_source::{BlockSource, CompositeBlockSource, RlpBlockFileSource, StoreBlockSource},
    era_parallel::{
        CheckpointReader, ERA_DONE_FILE, EraDoneManifest, EraOptions, EraStartRecord,
        bootstrap_era, bootstrap_era_from_checkpoint, export_checkpoint,
        export_checkpoint_from_flat, export_checkpoint_from_tries, import_era_from_source,
        merge_eras, run_era_blocks,
    },
    index::{
        FLAT_CHANGES_TAG, FlatChanges, WIDE_FLAT_CHANGES_CHUNK_SIZE, WIDE_TRIE_CHECKPOINT_STRIDE,
        decode_flat_changes, encode_flat_changes, flat_changes_chunk_size, index_key,
    },
};
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Address, H160, H256, U256,
    evm::calculate_create_address,
    types::{
        AccountState, Block, BlockBody, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount,
        TxKind,
    },
};
use ethrex_storage::{
    EngineType, Store, StoreConfig, UNCOMPUTED_STORAGE_ROOT, store::AccountProof,
};
use tokio_util::sync::CancellationToken;

/// Main-store and archive block caches for these tests.
const TEST_BLOCK_CACHE: usize = 64 * 1024 * 1024;

/// `SSTORE(calldata[0..32], calldata[32..64])`.
const STORE_CODE: [u8; 8] = [0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00];
const STORE_CONTRACT: Address = H160([0x5e; 20]);
/// `SSTORE(0, BLOCKHASH(calldata[0..32]))`.
const BLOCKHASH_CODE: [u8; 8] = [0x60, 0x00, 0x35, 0x40, 0x60, 0x00, 0x55, 0x00];
const BLOCKHASH_CONTRACT: Address = H160([0xb4; 20]);
const RECIPIENT: Address = H160([0x7e; 20]);

/// The block the first era ends at and the second starts after.
const SPLIT: u64 = 12;
/// The chain's last block.
const HEAD: u64 = 24;
/// The block whose hash the second era's first block reads.
const READ_BACK: u64 = SPLIT - 5;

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
/// transferred, a contract deployed, and in the second era's first block a read of an earlier
/// block's hash.
fn transaction_for(n: u64) -> Option<(TxKind, u64, Bytes)> {
    match n {
        1 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(1, 0x11))),
        2 => Some((TxKind::Call(RECIPIENT), 1_000_000, Bytes::new())),
        3 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(2, 0x22))),
        4 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(1, 0))),
        5 => Some((TxKind::Create, 0, deploy_code())),
        9 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(3, 0x33))),
        n if n == SPLIT + 1 => Some((
            TxKind::Call(BLOCKHASH_CONTRACT),
            0,
            Bytes::from(word(READ_BACK).to_vec()),
        )),
        15 => Some((TxKind::Call(STORE_CONTRACT), 0, store_call(2, 0))),
        18 => Some((TxKind::Call(RECIPIENT), 2_000_000, Bytes::new())),
        _ => None,
    }
}

fn genesis(sender: Address) -> Genesis {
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

/// What the test reads back at every block.
fn tracked(sender: Address) -> Tracked {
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

/// A main store at `dir/db` with an archive in `mode` (with `stride` for a sparse one) at
/// `dir/archive`: on `genesis`, flat key-values generated, or empty with `genesis`'s chain
/// configuration only, for an era from a checkpoint.
async fn era_node(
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
async fn era_node_in(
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
        common::wait_for_flat_key_values(&store).await;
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
async fn build_reference(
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

/// Asserts `era` serves every block of `numbers` as `reference` does.
fn assert_serves_as_reference(
    era: &Store,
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
        assert_eq!(read(era), read(reference), "block {number}");
    }
}

/// Two eras, split at a trie checkpoint, SHALL end at the states the whole chain has at their
/// last blocks, the second's first block reading an earlier block's hash through the ancestors
/// it was started with, and each era's archive SHALL serve the blocks it covers, its start
/// included, as the whole chain's store does. With full and sparse archives, in either history
/// key layout.
#[tokio::test(flavor = "multi_thread")]
async fn two_eras_match_the_whole_chain() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let tracked = tracked(sender);

    for (schema, mode, stride) in [HistorySchema::CURRENT, HistorySchema::V1]
        .into_iter()
        .flat_map(|schema| {
            [(ArchiveMode::Full, None), (ArchiveMode::Sparse, Some(4))]
                .map(|(mode, stride)| (schema, mode, stride))
        })
    {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (reference, _reference_archive) = era_node_in(
            &dir.path().join("reference"),
            mode,
            stride,
            &genesis,
            true,
            schema,
        )
        .await;
        let (headers, blocks) = build_reference(&reference, chain_id, &key).await;
        let split = &headers[SPLIT as usize];

        let checkpoint = dir.path().join("checkpoint");
        export_checkpoint(&reference, SPLIT, &checkpoint).expect("export the checkpoint");

        // The first era, from genesis.
        let era0_dir = dir.path().join("era0");
        let (era0, archive0) = era_node_in(&era0_dir, mode, stride, &genesis, true, schema).await;
        let blockchain0 = Blockchain::default_with_store(era0.clone());
        let done0 = run_era_blocks(
            &era0,
            &blockchain0,
            blocks[..SPLIT as usize].to_vec(),
            Some(&archive0),
            &era0_dir,
        )
        .await
        .expect("run the first era");

        // The second era, from the checkpoint and the ancestors its blocks read.
        let era1_dir = dir.path().join("era1");
        let (era1, archive1) = era_node_in(&era1_dir, mode, stride, &genesis, false, schema).await;
        let ancestors = &headers[..SPLIT as usize];
        let mut bodies = Vec::new();
        for number in SPLIT - 6..=SPLIT {
            let body: BlockBody = reference
                .get_block_body(number)
                .await
                .expect("read body")
                .expect("body held");
            bodies.push((headers[number as usize].hash(), body));
        }
        bootstrap_era(&era1, &checkpoint, split, ancestors, &bodies)
            .await
            .expect("start the second era");
        let blockchain1 = Blockchain::default_with_store(era1.clone());
        let done1 = run_era_blocks(
            &era1,
            &blockchain1,
            blocks[SPLIT as usize..].to_vec(),
            Some(&archive1),
            &era1_dir,
        )
        .await
        .expect("run the second era");

        // The eras meet at the split, and end where the chain does.
        assert_eq!((done0.start_block, done0.end_block), (0, SPLIT));
        assert_eq!(done0.end_state_root, split.state_root);
        assert_eq!((done1.start_block, done1.end_block), (SPLIT, HEAD));
        assert_eq!(done1.start_state_root, done0.end_state_root);
        let head = &headers[HEAD as usize];
        assert_eq!(done1.end_state_root, head.state_root);
        assert_eq!(done1.end_block_hash, head.hash());
        assert_eq!(
            (done0.archive_mode, done0.trie_checkpoint_stride),
            (done1.archive_mode, done1.trie_checkpoint_stride)
        );
        assert_eq!(
            EraDoneManifest::read(&era1_dir).expect("read the era's manifest"),
            done1
        );

        // The second era's first block read the hash of a block before it.
        let stored = era1
            .state_view_at(HEAD, head.state_root)
            .expect("open state")
            .expect("head state served")
            .storage_at(BLOCKHASH_CONTRACT, H256::zero())
            .expect("read slot");
        assert_eq!(
            stored,
            Some(U256::from_big_endian(
                headers[READ_BACK as usize].hash().as_bytes()
            ))
        );

        assert_serves_as_reference(&era0, &reference, &headers, 0..=SPLIT, &tracked);
        assert_serves_as_reference(&era1, &reference, &headers, SPLIT..=HEAD, &tracked);
    }
}

/// An account read for its balance, nonce and code hash (`account_info`) SHALL take them
/// straight from a sparse archive's flat history at a block inside a window merkleized once,
/// leaving the storage root the window did not compute as it is instead of rebuilding the
/// block's tries, while the account's full state (`account_state`) still gives the exact
/// root.
#[tokio::test(flavor = "multi_thread")]
async fn account_info_reads_accounts_inside_a_window_without_their_storage_root() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) = era_node(
        &dir.path().join("reference"),
        ArchiveMode::Sparse,
        Some(4),
        &genesis,
        true,
    )
    .await;
    let (headers, blocks) = build_reference(&reference, chain_id, &key).await;

    // Windows end at the trie checkpoints, every fourth block: the contract's storage, written
    // by blocks 1, 3 and 9, has no computed root in the blocks of a window before its last.
    let era_dir = dir.path().join("era");
    let (era, archive) = era_node(&era_dir, ArchiveMode::Sparse, Some(4), &genesis, true).await;
    let blockchain = Blockchain::default_with_store(era.clone());
    run_era_blocks(
        &era,
        &blockchain,
        blocks[..SPLIT as usize].to_vec(),
        Some(&archive),
        &era_dir,
    )
    .await
    .expect("run the era");

    for number in 1..SPLIT {
        let header = &headers[number as usize];
        let view = |store: &Store| {
            store
                .state_view_at(number, header.state_root)
                .expect("open state")
                .unwrap_or_else(|| panic!("block {number}'s state is served"))
        };
        let exact = view(&reference)
            .account_state(STORE_CONTRACT)
            .expect("read the contract")
            .expect("the contract exists");
        let archived = view(&era);
        assert_eq!(
            archived
                .account_state(STORE_CONTRACT)
                .expect("read the contract"),
            Some(exact),
            "block {number}"
        );
        let info = archived
            .account_info(STORE_CONTRACT)
            .expect("read the contract")
            .expect("the contract exists");
        assert_eq!(
            (info.balance, info.nonce, info.code_hash),
            (exact.balance, exact.nonce, exact.code_hash),
            "block {number}"
        );
        assert!(
            info.storage_root == UNCOMPUTED_STORAGE_ROOT || info.storage_root == exact.storage_root,
            "block {number}: unexpected storage root {:#x}",
            info.storage_root
        );
        // An account whose storage no block changed reads alike both ways.
        assert_eq!(
            archived.account_info(sender).expect("read the sender"),
            archived.account_state(sender).expect("read the sender"),
            "block {number}"
        );
    }
}

/// A sparse archive whose checkpoints are [`WIDE_TRIE_CHECKPOINT_STRIDE`] or 32768 blocks apart,
/// holding fewer blocks than one interval, SHALL prove every block it ran exactly as the store
/// that ran the whole chain with a full archive does, each proof checked against the block's
/// state root. The blocks between the lowest one and the disk edge are rebuilt from the nearer
/// of the two, below or above, through flat-changes records of [`WIDE_FLAT_CHANGES_CHUNK_SIZE`]
/// blocks at the first stride and of half an interval, 16384 blocks, at the second, that also
/// name what every other block of the era changed: the first block's rebuild reads the changes
/// of all of them, and applies only its own. One window covers the era, and leaves the
/// contract's storage root uncomputed at blocks inside it.
#[tokio::test(flavor = "multi_thread")]
async fn wide_sparse_intervals_prove_every_block_as_the_whole_chain() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let tracked = tracked(sender);
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) = era_node(
        &dir.path().join("reference"),
        ArchiveMode::Full,
        None,
        &genesis,
        true,
    )
    .await;
    let (headers, blocks) = build_reference(&reference, chain_id, &key).await;
    let slot_keys: Vec<H256> = tracked.slots.iter().map(|(_, slot)| *slot).collect();

    for (stride, chunk) in [
        (WIDE_TRIE_CHECKPOINT_STRIDE, WIDE_FLAT_CHANGES_CHUNK_SIZE),
        (32768, 16384),
    ] {
        assert_eq!(flat_changes_chunk_size(stride), chunk, "stride {stride}");
        let era_dir = dir.path().join(format!("era-{stride}"));
        let (era, archive) =
            era_node(&era_dir, ArchiveMode::Sparse, Some(stride), &genesis, true).await;
        let blockchain = Blockchain::default_with_store(era.clone());
        run_era_blocks(
            &era,
            &blockchain,
            blocks[..SPLIT as usize].to_vec(),
            Some(&archive),
            &era_dir,
        )
        .await
        .unwrap_or_else(|error| panic!("run the era at stride {stride}: {error}"));

        for number in 0..=SPLIT {
            let header = &headers[number as usize];
            let contract = era
                .state_view_at(number, header.state_root)
                .expect("open state")
                .unwrap_or_else(|| panic!("stride {stride}: block {number}'s state is served"))
                .account_info(STORE_CONTRACT)
                .expect("read the contract")
                .expect("the contract exists");
            let exact_contract = reference
                .state_view_at(number, header.state_root)
                .expect("open reference state")
                .unwrap_or_else(|| panic!("reference block {number}'s state is served"))
                .account_state(STORE_CONTRACT)
                .expect("read reference contract")
                .expect("reference contract exists");
            assert!(
                contract.storage_root == UNCOMPUTED_STORAGE_ROOT
                    || contract.storage_root == exact_contract.storage_root,
                "stride {stride}: block {number}: unexpected storage root {:#x}",
                contract.storage_root
            );
            for address in &tracked.accounts {
                let proof = era
                    .get_account_proof_at(number, header.state_root, *address, &slot_keys)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("stride {stride}: prove {address:?} at block {number}: {error}")
                    })
                    .unwrap_or_else(|| {
                        panic!("stride {stride}: {address:?} proven at block {number}")
                    });
                common::verify_account_proof(header.state_root, *address, &proof);
                let exact = reference
                    .get_account_proof_at(number, header.state_root, *address, &slot_keys)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("prove {address:?} at block {number} on the whole chain: {error}")
                    })
                    .unwrap_or_else(|| {
                        panic!("{address:?} proven at block {number} on the whole chain")
                    });
                assert_eq!(
                    proof_parts(proof),
                    proof_parts(exact),
                    "stride {stride}: proof of {address:?} at block {number}"
                );
            }
        }
        drop(blockchain);
        era.shutdown()
            .await
            .unwrap_or_else(|error| panic!("shut the era at stride {stride} down: {error}"));
    }
}

/// The legacy layout of a flat-changes record, the one archives wrote before records were
/// kept compact: `varint(accounts) || accounts || varint(storage accounts) || per account:
/// hashed address || varint(slots) || slots`.
fn legacy_flat_changes(changes: &FlatChanges) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }
    let mut legacy = Vec::new();
    varint(&mut legacy, changes.accounts.len() as u64);
    for account in &changes.accounts {
        legacy.extend_from_slice(account.as_bytes());
    }
    varint(&mut legacy, changes.storage.len() as u64);
    for (account, slots) in &changes.storage {
        legacy.extend_from_slice(account.as_bytes());
        varint(&mut legacy, slots.len() as u64);
        for slot in slots {
            legacy.extend_from_slice(slot.as_bytes());
        }
    }
    legacy
}

/// A database record: its key and value.
type RawRecord = (Box<[u8]>, Box<[u8]>);

/// The accounts and, per account, the slots some blocks changed.
type ChangedKeys = (BTreeSet<H256>, BTreeMap<H256, BTreeSet<H256>>);

/// Splits the one flat-changes record of the sparse archive at `path` (layout 2, nothing else
/// holding it open), keyed at its highest block, into the two records two commits, one up to
/// block `split` and one past it, would have written: the accounts and slots blocks up to
/// `split` changed, keyed at `split`, in the legacy layout, and those of the blocks after it
/// in the compact one, keyed where the record was. The blocks each account and slot changed
/// are read from the archive's flat history, which holds an entry per block that changed one;
/// together the two records name what the one did.
fn split_flat_changes_record_into_both_layouts(path: &Path, split: u64) {
    let options = rocksdb::Options::default();
    let names = rocksdb::DB::list_cf(&options, path).expect("list the archive's column families");
    let db = rocksdb::DB::open_cf(&options, path, &names).expect("open the archive");
    let cf = |name: &str| db.cf_handle(name).expect("a column family");
    let read_all = |name: &str| -> Vec<RawRecord> {
        db.iterator_cf(cf(name), rocksdb::IteratorMode::Start)
            .map(|record| record.expect("read the archive"))
            .collect()
    };
    let records: Vec<RawRecord> = read_all("block_reverse_index")
        .into_iter()
        .filter(|(key, _)| key.len() == 9 && key.last() == Some(&FLAT_CHANGES_TAG))
        .collect();
    let [(record_key, record)] = records.as_slice() else {
        panic!("{} flat-changes records, not one", records.len());
    };
    let block_of = |bytes: &[u8]| u64::from(u32::from_be_bytes(bytes.try_into().expect("a block")));
    let hash = |bytes: &[u8]| H256::from_slice(bytes);
    let mut parts: [ChangedKeys; 2] = Default::default();
    for (key, _) in read_all("account_flat_history") {
        assert_eq!(key.len(), 36, "a layout 2 account history key");
        let part = &mut parts[usize::from(block_of(&key[32..]) > split)];
        part.0.insert(hash(&key[..32]));
    }
    for (key, _) in read_all("storage_flat_history") {
        assert_eq!(key.len(), 68, "a layout 2 storage history key");
        let part = &mut parts[usize::from(block_of(&key[64..]) > split)];
        part.1
            .entry(hash(&key[..32]))
            .or_default()
            .insert(hash(&key[32..64]));
    }
    let [low, high] = parts.map(|(accounts, storage)| FlatChanges {
        accounts: accounts.into_iter().collect(),
        storage: storage
            .into_iter()
            .map(|(account, slots)| (account, slots.into_iter().collect()))
            .collect(),
    });
    // Together they name what the one record did.
    let whole = decode_flat_changes(record).expect("decode the flat-changes record");
    let accounts: BTreeSet<H256> = low.accounts.iter().chain(&high.accounts).copied().collect();
    assert_eq!(
        accounts,
        whole.accounts.iter().copied().collect::<BTreeSet<_>>()
    );
    let slots = |changes: &FlatChanges| -> BTreeSet<(H256, H256)> {
        changes
            .storage
            .iter()
            .flat_map(|(account, slots)| slots.iter().map(move |slot| (*account, *slot)))
            .collect()
    };
    assert_eq!(&slots(&low) | &slots(&high), slots(&whole));
    assert!(!low.accounts.is_empty() && !high.accounts.is_empty());

    let compact = encode_flat_changes(&high);
    assert!(
        compact.starts_with(&[0xFF; 10]),
        "the later blocks' record is compact"
    );
    let legacy = legacy_flat_changes(&low);
    assert_eq!(decode_flat_changes(&legacy).ok(), Some(low));
    let index = cf("block_reverse_index");
    db.put_cf(index, index_key(split, FLAT_CHANGES_TAG), legacy)
        .expect("write the earlier blocks' record");
    db.put_cf(index, record_key, compact)
        .expect("write the later blocks' record");
    db.flush_cf(index).expect("flush the block index");
}

/// A sparse archive whose flat-changes records are held partly in the legacy layout and
/// partly in the compact one, as an archive written before records were kept compact and
/// extended since holds them, SHALL prove every block it ran exactly as the store that ran the
/// whole chain with a full archive does, each proof checked against the block's state root:
/// the rebuilds of blocks below the split read records of both layouts, those above it the
/// compact one only.
#[tokio::test(flavor = "multi_thread")]
async fn sparse_proofs_rebuild_from_flat_changes_records_of_both_layouts() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let tracked = tracked(sender);
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) = era_node(
        &dir.path().join("reference"),
        ArchiveMode::Full,
        None,
        &genesis,
        true,
    )
    .await;
    let (headers, blocks) = build_reference(&reference, chain_id, &key).await;
    let slot_keys: Vec<H256> = tracked.slots.iter().map(|(_, slot)| *slot).collect();

    let (mode, stride) = (ArchiveMode::Sparse, Some(WIDE_TRIE_CHECKPOINT_STRIDE));
    let era_dir = dir.path().join("era");
    let (era, archive) = era_node(&era_dir, mode, stride, &genesis, true).await;
    let blockchain = Blockchain::default_with_store(era.clone());
    run_era_blocks(
        &era,
        &blockchain,
        blocks[..SPLIT as usize].to_vec(),
        Some(&archive),
        &era_dir,
    )
    .await
    .expect("run the era");
    drop(blockchain);
    era.shutdown().await.expect("shut the era down");
    drop(era);
    drop(archive);

    split_flat_changes_record_into_both_layouts(&era_dir.join("archive"), SPLIT / 2);

    let (era, _archive) = era_node(&era_dir, mode, stride, &genesis, false).await;
    for number in 0..=SPLIT {
        let header = &headers[number as usize];
        for address in &tracked.accounts {
            let proof = era
                .get_account_proof_at(number, header.state_root, *address, &slot_keys)
                .await
                .unwrap_or_else(|error| panic!("prove {address:?} at block {number}: {error}"))
                .unwrap_or_else(|| panic!("{address:?} proven at block {number}"));
            common::verify_account_proof(header.state_root, *address, &proof);
            let exact = reference
                .get_account_proof_at(number, header.state_root, *address, &slot_keys)
                .await
                .unwrap_or_else(|error| {
                    panic!("prove {address:?} at block {number} on the whole chain: {error}")
                })
                .unwrap_or_else(|| {
                    panic!("{address:?} proven at block {number} on the whole chain")
                });
            assert_eq!(
                proof_parts(proof),
                proof_parts(exact),
                "proof of {address:?} at block {number}"
            );
        }
    }
    era.shutdown().await.expect("shut the era down");
}

/// Every account, slot and code a checkpoint holds, in order.
type Entries = (
    Vec<(H256, AccountState)>,
    Vec<(H256, H256, U256)>,
    Vec<(H256, Bytes)>,
);

fn checkpoint_entries(dir: &Path) -> Entries {
    let reader = CheckpointReader::open(dir).expect("open checkpoint");
    let accounts = reader
        .accounts()
        .expect("read accounts")
        .collect::<Result<Vec<_>, _>>()
        .expect("read accounts");
    let storages = reader
        .storages()
        .expect("read slots")
        .collect::<Result<Vec<_>, _>>()
        .expect("read slots");
    let codes = reader
        .codes()
        .expect("read codes")
        .collect::<Result<Vec<_>, _>>()
        .expect("read codes");
    (accounts, storages, codes)
}

/// A checkpoint written in one pass over the flat key-values, at a block inside a window of
/// blocks merkleized once, SHALL take an account whose storage root the window left
/// uncomputed, and that account's slots, from the block's tries, and so hold exactly what
/// walking them gives; installed on an empty store, it SHALL hash to the block's state root.
/// With a sparse archive, whose windows end at its trie checkpoints (see
/// `account_info_reads_accounts_inside_a_window_without_their_storage_root`, which checks
/// that some blocks here leave a root uncomputed).
#[tokio::test(flavor = "multi_thread")]
async fn flat_checkpoint_export_inside_a_window_matches_the_trie_walk() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) = era_node(
        &dir.path().join("reference"),
        ArchiveMode::Sparse,
        Some(4),
        &genesis,
        true,
    )
    .await;
    let (headers, blocks) = build_reference(&reference, chain_id, &key).await;

    let era_dir = dir.path().join("era");
    let (era, archive) = era_node(&era_dir, ArchiveMode::Sparse, Some(4), &genesis, true).await;
    let blockchain = Blockchain::default_with_store(era.clone());
    run_era_blocks(
        &era,
        &blockchain,
        blocks[..SPLIT as usize].to_vec(),
        Some(&archive),
        &era_dir,
    )
    .await
    .expect("run the era");

    for number in 1..=SPLIT {
        let header = &headers[number as usize];
        let flat = dir.path().join(format!("flat-{number}"));
        let manifest = export_checkpoint_from_flat(&era, Some(&archive), number, &flat)
            .expect("export from the flat key-values")
            .unwrap_or_else(|| panic!("the flat key-values give block {number}"));
        let walked = dir.path().join(format!("walked-{number}"));
        let walked_manifest =
            export_checkpoint_from_tries(&era, number, &walked).expect("walk the tries");
        assert_eq!(manifest, walked_manifest, "block {number}");
        assert_eq!(
            checkpoint_entries(&flat),
            checkpoint_entries(&walked),
            "block {number}"
        );
        let target = Store::new(
            dir.path().join(format!("target-{number}")),
            EngineType::RocksDB,
        )
        .expect("open target store");
        let installed = bootstrap_era_from_checkpoint(&target, &flat, header)
            .await
            .unwrap_or_else(|error| panic!("install block {number}'s flat checkpoint: {error}"));
        assert_eq!(installed.state_root, header.state_root, "block {number}");
    }
}

/// Blocks 0 to [`HEAD`] of `reference`, as it stores them.
async fn reference_blocks(reference: &Store) -> Vec<Block> {
    let mut blocks = Vec::new();
    for number in 0..=HEAD {
        let header = reference
            .get_block_header(number)
            .expect("read header")
            .expect("header held");
        let body = reference
            .get_block_body(number)
            .await
            .expect("read body")
            .expect("body held");
        blocks.push(Block::new(header, body));
    }
    blocks
}

/// Writes `blocks` RLP-encoded back to back, as `ethrex export` does.
fn write_block_file(path: &Path, blocks: &[Block]) {
    use ethrex_rlp::encode::RLPEncode;
    let mut bytes = Vec::new();
    for block in blocks {
        block.encode(&mut bytes);
    }
    std::fs::write(path, bytes).expect("write block file");
}

/// The era of the blocks after `from` up to `to`, from the checkpoint in `checkpoint` when it
/// does not start at genesis, tied to the hash `headers` give block `to`.
fn era_options(
    headers: &[BlockHeader],
    (from, to): (u64, u64),
    checkpoint: Option<&Path>,
) -> EraOptions {
    EraOptions {
        from,
        to,
        checkpoint: checkpoint.map(Path::to_path_buf),
        expected_end_block_hash: Some(headers[to as usize].hash()),
    }
}

/// Runs the era of `options` from `source` in `dir`, a new era's directory, then shuts its
/// store down so that its databases can be opened again. Returns its manifest.
async fn run_era_from_source(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
    genesis: &Genesis,
    source: &mut dyn BlockSource,
    options: &EraOptions,
) -> EraDoneManifest {
    let (store, archive) = era_node(dir, mode, stride, genesis, options.from == 0).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let done = import_era_from_source(
        &store,
        &blockchain,
        source,
        options,
        Some(&archive),
        dir,
        &CancellationToken::new(),
    )
    .await
    .expect("run the era");
    drop(blockchain);
    store.shutdown().await.expect("shut the era's store down");
    done
}

/// An account proof's parts, comparable.
type ProofParts = (
    Vec<Vec<u8>>,
    Option<AccountState>,
    Vec<(Vec<Vec<u8>>, H256, U256)>,
);

fn proof_parts(proof: AccountProof) -> ProofParts {
    (
        proof.proof,
        proof.account,
        proof
            .storage_proof
            .into_iter()
            .map(|slot| (slot.proof, slot.key, slot.value))
            .collect(),
    )
}

/// Merges the eras in `eras` into `merged`, and asserts the merged node serves every block
/// as `reference` does: its state, its account and storage proofs, and its header.
async fn assert_merged_eras_serve_as_reference(
    eras: &[&Path],
    merged: &Path,
    reference: &Store,
    headers: &[BlockHeader],
    tracked: &Tracked,
) {
    let dirs: Vec<_> = eras.iter().map(|dir| common::eras::era_dirs(dir)).collect();
    let out = common::eras::era_dirs(merged);
    merge_eras(&dirs, &out, |path| {
        Store::new_with_config(path, EngineType::RocksDB, common::without_archive())
    })
    .await
    .expect("merge the eras");
    let archive = Arc::new(
        RocksDbArchiveStore::open_existing(&out.archive).expect("open the merged archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let store = Store::new_with_config(&out.db, EngineType::RocksDB, config)
        .expect("open the merged store");
    store.load_initial_state().await.expect("load the head");
    assert_eq!(
        store.get_latest_block_number().expect("read the head"),
        HEAD
    );
    assert_serves_as_reference(&store, reference, headers, 0..=HEAD, tracked);
    let slot_keys: Vec<H256> = tracked.slots.iter().map(|(_, slot)| *slot).collect();
    for number in 0..=HEAD {
        let header = &headers[number as usize];
        assert_eq!(
            store.get_block_header(number).expect("read header"),
            Some(header.clone()),
            "header of block {number}"
        );
        for address in &tracked.accounts {
            let prove = |store: &Store| {
                let store = store.clone();
                let slot_keys = slot_keys.clone();
                let address = *address;
                let state_root = header.state_root;
                async move {
                    store
                        .get_account_proof_at(number, state_root, address, &slot_keys)
                        .await
                        .unwrap_or_else(|error| {
                            panic!("prove {address:?} at block {number}: {error}")
                        })
                        .map(proof_parts)
                }
            };
            let merged_proof = prove(&store).await;
            assert!(
                merged_proof.is_some(),
                "{address:?} proven at block {number}"
            );
            assert_eq!(
                merged_proof,
                prove(reference).await,
                "proof of {address:?} at block {number}"
            );
        }
    }
    store.shutdown().await.expect("shut the merged store down");
}

/// Two eras read from block sources, one from genesis through blocks from a file and then
/// from another node's database across a seam, one from a checkpoint through a directory of
/// block files, each tied to its last block's hash, SHALL end at the chain's states, leave
/// their start records, and merge into a node that serves every block's state and proofs, the
/// seams included, as the store that ran the whole chain does. With full and sparse archives.
#[tokio::test(flavor = "multi_thread")]
async fn eras_from_block_files_and_another_database_merge_into_the_whole_chain() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let tracked = tracked(sender);

    for (mode, stride) in [(ArchiveMode::Full, None), (ArchiveMode::Sparse, Some(4))] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (reference, _reference_archive) =
            era_node(&dir.path().join("reference"), mode, stride, &genesis, true).await;
        let (headers, _) = build_reference(&reference, chain_id, &key).await;
        let blocks = reference_blocks(&reference).await;
        // Blocks up to 6 in one file, the whole chain in two files of a directory.
        let early = dir.path().join("early.rlp");
        write_block_file(&early, &blocks[..=6]);
        let files = dir.path().join("blocks");
        std::fs::create_dir_all(&files).expect("create directory");
        write_block_file(&files.join("a.rlp"), &blocks[..=SPLIT as usize]);
        write_block_file(&files.join("b.rlp"), &blocks[SPLIT as usize + 1..]);
        let checkpoint = dir.path().join("checkpoint");
        export_checkpoint(&reference, SPLIT, &checkpoint).expect("export the checkpoint");

        // From genesis: the file up to block 6, the reference's database after it.
        let era0_dir = dir.path().join("era0");
        let mut seam = CompositeBlockSource::new(
            Box::new(RlpBlockFileSource::new(&early).expect("open the file")),
            6,
            Box::new(StoreBlockSource::new(reference.clone())),
        );
        let done0 = run_era_from_source(
            &era0_dir,
            mode,
            stride,
            &genesis,
            &mut seam,
            &era_options(&headers, (0, SPLIT), None),
        )
        .await;
        assert_eq!((done0.start_block, done0.end_block), (0, SPLIT));
        assert_eq!(done0.end_block_hash, headers[SPLIT as usize].hash());

        // From the checkpoint: the directory of files, the ancestors read from it too.
        let era1_dir = dir.path().join("era1");
        let mut directory = RlpBlockFileSource::new(&files).expect("open the files");
        let done1 = run_era_from_source(
            &era1_dir,
            mode,
            stride,
            &genesis,
            &mut directory,
            &era_options(&headers, (SPLIT, HEAD), Some(&checkpoint)),
        )
        .await;
        assert_eq!((done1.start_block, done1.end_block), (SPLIT, HEAD));
        assert_eq!(done1.start_state_root, done0.end_state_root);
        assert_eq!(done1.end_state_root, headers[HEAD as usize].state_root);
        assert_eq!(
            EraStartRecord::read(&era1_dir).expect("read the start"),
            Some(EraStartRecord {
                start_block: SPLIT,
                start_block_hash: headers[SPLIT as usize].hash(),
                start_state_root: headers[SPLIT as usize].state_root,
                target_end_block: HEAD,
            })
        );

        assert_merged_eras_serve_as_reference(
            &[&era0_dir, &era1_dir],
            &dir.path().join("merged"),
            &reference,
            &headers,
            &tracked,
        )
        .await;
    }
}

/// An era whose last block does not have the hash it is expected to SHALL fail without
/// writing its manifest, and a block source whose blocks do not continue one another SHALL
/// stop the era at the first that does not.
#[tokio::test(flavor = "multi_thread")]
async fn an_era_not_ending_at_the_expected_block_writes_no_manifest() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) = era_node(
        &dir.path().join("reference"),
        ArchiveMode::Full,
        None,
        &genesis,
        true,
    )
    .await;
    let (headers, _) = build_reference(&reference, chain_id, &key).await;
    let blocks = reference_blocks(&reference).await;
    let file = dir.path().join("blocks.rlp");
    write_block_file(&file, &blocks);

    let era_dir = dir.path().join("era");
    let (store, archive) = era_node(&era_dir, ArchiveMode::Full, None, &genesis, true).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut options = era_options(&headers, (0, SPLIT), None);
    options.expected_end_block_hash = Some(H256::repeat_byte(0xee));
    let refused = import_era_from_source(
        &store,
        &blockchain,
        &mut RlpBlockFileSource::new(&file).expect("open the file"),
        &options,
        Some(&archive),
        &era_dir,
        &CancellationToken::new(),
    )
    .await;
    assert!(refused.is_err(), "an era ending at another block finished");
    assert!(!era_dir.join(ERA_DONE_FILE).exists());
    store.shutdown().await.expect("shut the store down");

    // Blocks that skip one stop the era before it runs them.
    let gap_dir = dir.path().join("gap");
    let gap = gap_dir.join("blocks");
    std::fs::create_dir_all(&gap).expect("create directory");
    let mut skipping = blocks[..=SPLIT as usize].to_vec();
    skipping.remove(5);
    write_block_file(&gap.join("a.rlp"), &skipping);
    let (store, archive) = era_node(&gap_dir, ArchiveMode::Full, None, &genesis, true).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let stopped = import_era_from_source(
        &store,
        &blockchain,
        &mut RlpBlockFileSource::new(&gap).expect("open the files"),
        &era_options(&headers, (0, SPLIT), None),
        Some(&archive),
        &gap_dir,
        &CancellationToken::new(),
    )
    .await;
    assert!(stopped.is_err(), "an era of blocks with a gap finished");
    assert!(!gap_dir.join(ERA_DONE_FILE).exists());
    assert!(store.get_latest_block_number().expect("read the head") < 5);
    store.shutdown().await.expect("shut the store down");
}

/// A block source that gives at most `batch` blocks at a time and cancels `cancel` once it
/// has given block `at`.
struct CancelAt {
    inner: RlpBlockFileSource,
    batch: usize,
    at: u64,
    cancel: CancellationToken,
}

impl BlockSource for CancelAt {
    fn read_ancestors(
        &mut self,
        first_header: u64,
        last_header: u64,
        first_body: u64,
    ) -> Result<(Vec<BlockHeader>, Vec<(H256, BlockBody)>), ethrex_storage::error::StoreError> {
        self.inner
            .read_ancestors(first_header, last_header, first_body)
    }

    fn read_batch(
        &mut self,
        next_block: u64,
        last_block: u64,
        max_blocks: usize,
    ) -> Result<Vec<Block>, ethrex_storage::error::StoreError> {
        let blocks = self
            .inner
            .read_batch(next_block, last_block, max_blocks.min(self.batch))?;
        if blocks.iter().any(|block| block.header.number >= self.at) {
            self.cancel.cancel();
        }
        Ok(blocks)
    }
}

/// An era from a checkpoint stopped halfway SHALL keep its start record and no manifest, and
/// run again on the same database SHALL not install its start again (its checkpoint is gone
/// by then), run the blocks after its head, end with the start it had, and merge with the era
/// before it into a node that serves every block as the whole chain does; run once more, it
/// SHALL return its manifest without running anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_era_resumes_from_its_head_and_merges_like_one_run() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let tracked = tracked(sender);
    let (mode, stride) = (ArchiveMode::Sparse, Some(4));
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) =
        era_node(&dir.path().join("reference"), mode, stride, &genesis, true).await;
    let (headers, _) = build_reference(&reference, chain_id, &key).await;
    let blocks = reference_blocks(&reference).await;
    let file = dir.path().join("blocks.rlp");
    write_block_file(&file, &blocks);
    let checkpoint = dir.path().join("checkpoint");
    export_checkpoint(&reference, SPLIT, &checkpoint).expect("export the checkpoint");

    let era0_dir = dir.path().join("era0");
    run_era_from_source(
        &era0_dir,
        mode,
        stride,
        &genesis,
        &mut RlpBlockFileSource::new(&file).expect("open the file"),
        &era_options(&headers, (0, SPLIT), None),
    )
    .await;

    // The second era stops once it has run block 18, three blocks at a time.
    let era1_dir = dir.path().join("era1");
    let (store, archive) = era_node(&era1_dir, mode, stride, &genesis, false).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    let options = era_options(&headers, (SPLIT, HEAD), Some(&checkpoint));
    let cancel = CancellationToken::new();
    let mut stopping = CancelAt {
        inner: RlpBlockFileSource::new(&file).expect("open the file"),
        batch: 3,
        at: 17,
        cancel: cancel.clone(),
    };
    let stopped = import_era_from_source(
        &store,
        &blockchain,
        &mut stopping,
        &options,
        Some(&archive),
        &era1_dir,
        &cancel,
    )
    .await;
    assert!(stopped.is_err(), "a cancelled era finished");
    assert_eq!(store.get_latest_block_number().expect("read the head"), 18);
    assert!(!era1_dir.join(ERA_DONE_FILE).exists());
    let record = EraStartRecord::read(&era1_dir)
        .expect("read the start")
        .expect("the start recorded");
    assert_eq!(
        (record.start_block, record.start_block_hash),
        (SPLIT, headers[SPLIT as usize].hash())
    );

    // Run again without the checkpoint: the start is not installed again.
    std::fs::remove_dir_all(&checkpoint).expect("remove the checkpoint");
    let done = import_era_from_source(
        &store,
        &blockchain,
        &mut RlpBlockFileSource::new(&file).expect("open the file"),
        &options,
        Some(&archive),
        &era1_dir,
        &CancellationToken::new(),
    )
    .await
    .expect("resume the era");
    assert_eq!((done.start_block, done.end_block), (SPLIT, HEAD));
    assert_eq!(done.start_state_root, headers[SPLIT as usize].state_root);
    assert_eq!(done.end_state_root, headers[HEAD as usize].state_root);
    assert_eq!(done.end_block_hash, headers[HEAD as usize].hash());
    assert_eq!(
        EraDoneManifest::read(&era1_dir).expect("read the manifest"),
        done
    );
    // Done: run once more, nothing runs and the manifest comes back.
    let again = import_era_from_source(
        &store,
        &blockchain,
        &mut RlpBlockFileSource::new(&file).expect("open the file"),
        &options,
        Some(&archive),
        &era1_dir,
        &CancellationToken::new(),
    )
    .await
    .expect("the done era");
    assert_eq!(again, done);
    drop(blockchain);
    store.shutdown().await.expect("shut the era's store down");
    drop(store);
    drop(archive);

    assert_merged_eras_serve_as_reference(
        &[&era0_dir, &era1_dir],
        &dir.path().join("merged"),
        &reference,
        &headers,
        &tracked,
    )
    .await;
}

/// An era whose source gives a few blocks at a time SHALL run them through one window pipeline
/// kept open from read to read, the window a read leaves pending stored by a later one, and
/// SHALL end with every block stored and canonical, at the block and state the reference chain
/// has there.
#[tokio::test(flavor = "multi_thread")]
async fn an_era_read_a_few_blocks_at_a_time_runs_through_one_pipeline() {
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);
    let chain_id = genesis.config.chain_id;
    let (mode, stride) = (ArchiveMode::Sparse, Some(4));
    let dir = tempfile::tempdir().expect("temporary directory");
    let (reference, _reference_archive) =
        era_node(&dir.path().join("reference"), mode, stride, &genesis, true).await;
    let (headers, _) = build_reference(&reference, chain_id, &key).await;
    let blocks = reference_blocks(&reference).await;
    let file = dir.path().join("blocks.rlp");
    write_block_file(&file, &blocks);

    let era_dir = dir.path().join("era");
    let (store, archive) = era_node(&era_dir, mode, stride, &genesis, true).await;
    let blockchain = Blockchain::default_with_store(store.clone());
    // Five blocks a read, where every fourth block ends a window: most reads end with a
    // window pending for the next one.
    let mut source = CancelAt {
        inner: RlpBlockFileSource::new(&file).expect("open the file"),
        batch: 5,
        at: u64::MAX,
        cancel: CancellationToken::new(),
    };
    let done = import_era_from_source(
        &store,
        &blockchain,
        &mut source,
        &era_options(&headers, (0, SPLIT), None),
        Some(&archive),
        &era_dir,
        &CancellationToken::new(),
    )
    .await
    .expect("run the era");
    assert_eq!(done.end_block, SPLIT);
    assert_eq!(done.end_block_hash, headers[SPLIT as usize].hash());
    assert_eq!(done.end_state_root, headers[SPLIT as usize].state_root);
    assert_eq!(
        store.get_latest_block_number().expect("read the head"),
        SPLIT
    );
    for header in &headers[..=SPLIT as usize] {
        assert_eq!(
            store
                .get_canonical_block_hash(header.number)
                .await
                .expect("read the canonical hash"),
            Some(header.hash()),
            "block {}",
            header.number
        );
    }
    drop(blockchain);
    store.shutdown().await.expect("shut the era's store down");
}

/// Offline `.era1` / era-parallel batches larger than EthrexDB v6's 255-slot unsealed rollback
/// window SHALL automatically sub-chunk, canonicalize, and checkpoint across the boundary
/// (`254, 255, 256, 257, ...`) without overflowing the ring buffer, producing bit-identical
/// state roots and verifiable historical proofs across both `run_era_blocks` and
/// `import_era_from_source`.
#[tokio::test(flavor = "multi_thread")]
async fn ethrexdb_v6_era_import_and_run_blocks_cross_255_ring_window_boundary() {
    const TOTAL_BLOCKS: u64 = 270;
    let key = sender_key();
    let sender = sender_address(&key);
    let genesis = genesis(sender);

    let dir = tempfile::tempdir().expect("temporary directory");
    let mut ref_store = Store::new("memory-v6-boundary", EngineType::InMemory).expect("memory");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis");
    let ref_bc = Blockchain::default_with_store(ref_store.clone());
    let genesis_header = ref_store
        .get_block_header(0)
        .expect("read")
        .expect("genesis");
    let genesis_body = ref_store
        .get_block_body(0)
        .await
        .expect("read")
        .expect("body");
    let mut blocks = vec![Block::new(genesis_header.clone(), genesis_body)];
    let mut parent = genesis_header.clone();
    let extra_blocks = common::extend_chain(&ref_store, &ref_bc, &parent, TOTAL_BLOCKS, 12);
    blocks.extend(extra_blocks);
    let headers: Vec<BlockHeader> = blocks.iter().map(|b| b.header.clone()).collect();
    parent = headers[TOTAL_BLOCKS as usize].clone();

    // 1. `run_era_blocks` on EngineType::EthrexDbHybrid + Sparse archive with 270 blocks in one call.
    let v6_dir_a = dir.path().join("v6-run-blocks");
    let archive_a = Arc::new(
        RocksDbArchiveStore::open_with_options(
            v6_dir_a.join("archive"),
            ArchiveMode::Sparse,
            16 * 1024 * 1024,
            Some(64),
        )
        .expect("open v6 archive A"),
    );
    let config_a = StoreConfig {
        archive: Some(archive_a.clone()),
        ..Default::default()
    };
    let mut store_a =
        Store::new_with_config(v6_dir_a.join("db"), EngineType::EthrexDbHybrid, config_a)
            .expect("open v6 store A");
    store_a
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis A");
    let bc_a = Blockchain::default_with_store(store_a.clone());
    let done_a = run_era_blocks(
        &store_a,
        &bc_a,
        blocks[1..].to_vec(),
        Some(&archive_a),
        &v6_dir_a,
    )
    .await
    .expect("run_era_blocks must cross 255-slot EthrexDB ring window");
    assert_eq!(done_a.end_block, TOTAL_BLOCKS);
    assert_eq!(done_a.end_block_hash, parent.hash());
    assert_eq!(done_a.end_state_root, parent.state_root);

    // 2. `import_era_from_source` on EngineType::EthrexDbHybrid + Sparse archive with a single 270-block batch.
    let file = dir.path().join("blocks-270.rlp");
    write_block_file(&file, &blocks);
    let v6_dir_b = dir.path().join("v6-import-source");
    let archive_b = Arc::new(
        RocksDbArchiveStore::open_with_options(
            v6_dir_b.join("archive"),
            ArchiveMode::Sparse,
            16 * 1024 * 1024,
            Some(64),
        )
        .expect("open v6 archive B"),
    );
    let config_b = StoreConfig {
        archive: Some(archive_b.clone()),
        ..Default::default()
    };
    let mut store_b =
        Store::new_with_config(v6_dir_b.join("db"), EngineType::EthrexDbHybrid, config_b)
            .expect("open v6 store B");
    store_b
        .add_initial_state(genesis.clone())
        .await
        .expect("genesis B");
    let bc_b = Blockchain::default_with_store(store_b.clone());
    let mut source = CancelAt {
        inner: RlpBlockFileSource::new(&file).expect("open blocks-270.rlp"),
        batch: 2048,
        at: u64::MAX,
        cancel: CancellationToken::new(),
    };
    let done_b = import_era_from_source(
        &store_b,
        &bc_b,
        &mut source,
        &era_options(&headers, (0, TOTAL_BLOCKS), None),
        Some(&archive_b),
        &v6_dir_b,
        &CancellationToken::new(),
    )
    .await
    .expect("import_era_from_source must cross 255-slot EthrexDB ring window");
    assert_eq!(done_b.end_block, TOTAL_BLOCKS);
    assert_eq!(done_b.end_block_hash, parent.hash());
    assert_eq!(done_b.end_state_root, parent.state_root);

    // Verify historical state & proofs across the exact ring boundary heights on both stores.
    for sample in [1u64, 64, 254, 255, 256, 257, TOTAL_BLOCKS] {
        let hdr = &headers[sample as usize];
        for (label, store) in [("run_era_blocks", &store_a), ("import_source", &store_b)] {
            assert_eq!(
                store.get_canonical_block_hash(sample).await.expect("canon"),
                Some(hdr.hash()),
                "{label} block {sample}"
            );
            let proof = store
                .get_account_proof_at(sample, hdr.state_root, sender, &[])
                .await
                .expect("proof")
                .unwrap_or_else(|| panic!("{label}: proof missing at block {sample}"));
            common::verify_account_proof(hdr.state_root, sender, &proof);
        }
    }

    drop(bc_a);
    drop(bc_b);
    store_a.shutdown().await.expect("shutdown A");
    store_b.shutdown().await.expect("shutdown B");
}
