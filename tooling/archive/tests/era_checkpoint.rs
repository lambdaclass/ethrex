//! Checkpoints of a block's whole state: exported from a store, at its live head or at a block
//! only its archive still holds, and installed on an empty store only when every trie rebuilt
//! from them hashes to what the block's header says.

mod common;

use std::{collections::BTreeSet, path::Path, sync::Arc};

use common::{Tracked, add_synthetic_block, load_genesis, make_canonical, snapshot};
use ethrex_archive::{
    ArchiveMode, RocksDbArchiveStore,
    era_parallel::{
        CheckpointReader, bootstrap_era_from_checkpoint, export_checkpoint,
        export_checkpoint_from_flat, export_checkpoint_from_tries, write_checkpoint,
    },
};
use ethrex_common::{
    Address, Bytes, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    seeded_hash::SeededHashMap,
    types::{AccountInfo, AccountState, AccountUpdate, BlockHeader, Code},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store, StoreConfig};

/// Main-store and archive block caches for these tests.
const TEST_BLOCK_CACHE: usize = 64 * 1024 * 1024;

const ALICE: Address = ethrex_common::H160([0xa1; 20]);
const BOB: Address = ethrex_common::H160([0xb0; 20]);
const CAROL: Address = ethrex_common::H160([0xc0; 20]);
const CONTRACT: Address = ethrex_common::H160([0xcc; 20]);
const VAULT: Address = ethrex_common::H160([0xdd; 20]);

fn slot(index: u64) -> H256 {
    H256::from_low_u64_be(index)
}

/// What the tests read back at every checkpoint.
fn tracked() -> Tracked {
    Tracked {
        accounts: vec![ALICE, BOB, CAROL, CONTRACT, VAULT],
        slots: (1..=5)
            .map(|index| (CONTRACT, slot(index)))
            .chain((1..=2).map(|index| (VAULT, slot(index))))
            .collect(),
    }
}

/// An update giving `address` `balance` and `nonce`, the code with hash `code_hash` (and
/// `code` itself when it is new), and writing `storage`.
fn update(
    address: Address,
    balance: u64,
    nonce: u64,
    code_hash: H256,
    code: Option<Code>,
    storage: &[(H256, u64)],
) -> AccountUpdate {
    let mut added_storage = SeededHashMap::default();
    for (key, value) in storage {
        added_storage.insert(*key, U256::from(*value));
    }
    AccountUpdate {
        address,
        removed: false,
        info: Some(AccountInfo {
            code_hash,
            balance: U256::from(balance),
            nonce,
        }),
        code,
        added_storage,
        removed_storage: false,
    }
}

/// A main store at `dir/db` with an archive in `mode` (with `stride` for a sparse one) at
/// `dir/archive`, on the test genesis, flat key-values generated.
async fn archive_node(dir: &Path, mode: ArchiveMode, stride: Option<u64>) -> Store {
    archive_node_and_archive(dir, mode, stride).await.0
}

/// [`archive_node`], and its archive.
async fn archive_node_and_archive(
    dir: &Path,
    mode: ArchiveMode,
    stride: Option<u64>,
) -> (Store, Arc<RocksDbArchiveStore>) {
    let archive = Arc::new(
        RocksDbArchiveStore::open_with_options(dir.join("archive"), mode, TEST_BLOCK_CACHE, stride)
            .expect("open archive"),
    );
    let config = StoreConfig {
        archive: Some(archive.clone()),
        ..StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE)
    };
    let mut store = Store::new_with_config(dir.join("db"), EngineType::RocksDB, config)
        .expect("open main store");
    store
        .add_initial_state(load_genesis())
        .await
        .expect("add genesis state");
    common::wait_for_flat_key_values(&store).await;
    (store, archive)
}

/// Builds a chain of `blocks` blocks on `store`'s genesis and makes it canonical: accounts
/// created, a transfer, a contract deployed with storage, its slots rewritten, cleared and
/// added, a second account with storage, and an account removed, then one nonce bump per
/// block. Past the commit threshold the oldest blocks' state is only in the archive. Returns
/// the headers, the genesis first.
async fn build_chain(store: &Store, blocks: u64) -> Vec<BlockHeader> {
    let code = Code::from_bytecode(
        Bytes::from(vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00]),
        &NativeCrypto,
    );
    let empty = *EMPTY_KECCAK_HASH;
    let script: Vec<Vec<AccountUpdate>> = vec![
        vec![
            update(ALICE, 1_000, 0, empty, None, &[]),
            update(BOB, 500, 0, empty, None, &[]),
        ],
        vec![update(
            CONTRACT,
            0,
            1,
            code.hash,
            Some(code.clone()),
            &[(slot(1), 1), (slot(2), 2), (slot(3), 3)],
        )],
        vec![
            update(ALICE, 900, 1, empty, None, &[]),
            update(CAROL, 100, 0, empty, None, &[]),
        ],
        vec![update(
            CONTRACT,
            0,
            1,
            code.hash,
            None,
            &[(slot(1), 11), (slot(2), 0), (slot(4), 4)],
        )],
        vec![update(
            VAULT,
            7,
            0,
            empty,
            None,
            &[(slot(1), 70), (slot(2), 71)],
        )],
        vec![update(
            CONTRACT,
            0,
            1,
            code.hash,
            None,
            &[(slot(3), 0), (slot(5), 5)],
        )],
        vec![AccountUpdate {
            address: BOB,
            removed: true,
            info: None,
            code: None,
            added_storage: SeededHashMap::default(),
            removed_storage: false,
        }],
    ];
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis header");
    let mut headers = vec![genesis];
    for number in 1..=blocks {
        let updates = match script.get(number as usize - 1) {
            Some(updates) => updates.clone(),
            None => vec![update(ALICE, 900, number, empty, None, &[])],
        };
        let parent = headers.last().expect("a parent").clone();
        headers.push(add_synthetic_block(store, &parent, &updates));
    }
    make_canonical(store, &headers[1..]).await;
    headers
}

/// Every account, slot and code a checkpoint holds, in order.
type Entries = (
    Vec<(H256, AccountState)>,
    Vec<(H256, H256, U256)>,
    Vec<(H256, Bytes)>,
);

fn entries(dir: &Path) -> Entries {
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

/// Installs the checkpoint in `checkpoint` on a new store in `dir` as the state of `header`,
/// and checks it holds what `source` holds at that block: every account, slot and code, read
/// back through its own tries, and the block as its head.
async fn assert_bootstraps_to_source(
    source: &Store,
    header: &BlockHeader,
    checkpoint: &Path,
    dir: &Path,
) {
    let target = Store::new(dir.join("db"), EngineType::RocksDB).expect("open target store");
    let manifest = bootstrap_era_from_checkpoint(&target, checkpoint, header)
        .await
        .expect("bootstrap from the checkpoint");
    assert_eq!(manifest.state_root, header.state_root);
    assert_eq!(
        target
            .get_block_header(header.number)
            .expect("read head")
            .map(|head| head.hash()),
        Some(header.hash())
    );
    assert_eq!(
        target.disk_edge_block().expect("read disk edge"),
        Some(header.number)
    );
    assert!(
        target
            .flatkeyvalue_fully_generated()
            .expect("read flat key-value marker")
    );

    let tracked = tracked();
    let source_view = source
        .state_view_at(header.number, header.state_root)
        .expect("open source state")
        .expect("source holds the block's state");
    let target_view = target
        .state_view_at(header.number, header.state_root)
        .expect("open bootstrapped state")
        .expect("bootstrapped store holds the block's state");
    assert_eq!(
        snapshot(&target_view, &tracked),
        snapshot(&source_view, &tracked)
    );

    // The whole state, walked through the bootstrapped store's own tries, is the checkpoint's.
    let again = dir.join("again");
    export_checkpoint_from_tries(&target, header.number, &again)
        .expect("export the bootstrapped state");
    assert_eq!(entries(&again), entries(checkpoint));
}

/// A checkpoint SHALL round-trip the state of the block it is taken at, at the live head and
/// at a block whose state only the archive holds, with full and sparse archives: installed on
/// an empty store, it gives every account, slot (cleared ones absent) and code the source
/// holds at that block, through tries that hash to the block's state root.
#[tokio::test]
async fn checkpoint_export_and_bootstrap_roundtrip_matches_live_state() {
    for (mode, stride) in [(ArchiveMode::Full, None), (ArchiveMode::Sparse, Some(4))] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let source = archive_node(&dir.path().join("source"), mode, stride).await;
        // Past the commit threshold, so block 4's state is in the archive only.
        let headers = build_chain(&source, 140).await;
        let head = headers.last().expect("a head").clone();

        for header in [headers[4].clone(), headers[8].clone(), head] {
            let checkpoint = dir.path().join(format!("checkpoint-{}", header.number));
            let manifest =
                export_checkpoint(&source, header.number, &checkpoint).expect("export checkpoint");
            assert_eq!(manifest.block_hash, header.hash());
            assert!(manifest.account_count > 0 && manifest.storage_count > 0);
            assert!(manifest.code_count > 0);
            assert_bootstraps_to_source(
                &source,
                &header,
                &checkpoint,
                &dir.path().join(format!("target-{}", header.number)),
            )
            .await;
        }
    }
}

/// Blocks on top of [`build_chain`]'s that wipe storage: `VAULT`'s wiped and rewritten in one
/// block, `CONTRACT` removed with its storage and re-created with other storage, and `VAULT`'s
/// last slot cleared, which leaves it with empty storage.
fn wipe_script() -> Vec<Vec<AccountUpdate>> {
    let code = Code::from_bytecode(
        Bytes::from(vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00]),
        &NativeCrypto,
    );
    let empty = *EMPTY_KECCAK_HASH;
    vec![
        vec![AccountUpdate {
            removed_storage: true,
            ..update(VAULT, 7, 0, empty, None, &[(slot(3), 73)])
        }],
        vec![AccountUpdate {
            address: CONTRACT,
            removed: true,
            info: None,
            code: None,
            added_storage: SeededHashMap::default(),
            removed_storage: false,
        }],
        vec![update(
            CONTRACT,
            0,
            1,
            code.hash,
            Some(code),
            &[(slot(9), 9)],
        )],
        vec![update(VAULT, 7, 0, empty, None, &[(slot(3), 0)])],
    ]
}

/// A checkpoint written in one pass over the flat key-values SHALL hold exactly what walking
/// the block's tries gives, at every block of a chain that creates, updates and removes
/// accounts and clears, wipes and rewrites storage, with full, sparse and plain archives:
/// below the disk edge from the archive's flat history, at it from the main database alone.
/// Installed on an empty store, each SHALL hash to its block's state root.
#[tokio::test]
async fn flat_checkpoint_export_matches_the_trie_walk() {
    for (mode, stride) in [
        (ArchiveMode::Full, None),
        (ArchiveMode::Sparse, Some(4)),
        (ArchiveMode::Plain, None),
    ] {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (source, archive) =
            archive_node_and_archive(&dir.path().join("source"), mode, stride).await;
        let mut headers = build_chain(&source, 8).await;
        let first_wipe = headers.len();
        for updates in wipe_script() {
            let parent = headers.last().expect("a parent").clone();
            headers.push(add_synthetic_block(&source, &parent, &updates));
        }
        make_canonical(&source, &headers[first_wipe..]).await;
        // Every block's state on disk and in the archive: the head is the disk edge.
        source
            .commit_through_head()
            .await
            .expect("commit the chain to disk");
        let head = headers.last().expect("a head").clone();

        for header in &headers[1..] {
            let number = header.number;
            let flat = dir.path().join(format!("flat-{number}"));
            let manifest = export_checkpoint_from_flat(&source, Some(&archive), number, &flat)
                .expect("export from the flat key-values")
                .unwrap_or_else(|| panic!("the flat key-values give block {number} ({mode:?})"));
            assert_eq!(
                manifest.block_hash,
                header.hash(),
                "block {number} ({mode:?})"
            );
            // A plain archive keeps no trie nodes: only the head's tries can be walked.
            if mode != ArchiveMode::Plain || number == head.number {
                let walked = dir.path().join(format!("walked-{number}"));
                let walked_manifest = export_checkpoint_from_tries(&source, number, &walked)
                    .expect("export by walking the tries");
                assert_eq!(manifest, walked_manifest, "block {number} ({mode:?})");
                assert_eq!(
                    entries(&flat),
                    entries(&walked),
                    "block {number} ({mode:?})"
                );
            }
            let target = Store::new(
                dir.path().join(format!("target-{number}")),
                EngineType::RocksDB,
            )
            .expect("open target store");
            let installed = bootstrap_era_from_checkpoint(&target, &flat, header)
                .await
                .unwrap_or_else(|error| {
                    panic!("install block {number}'s flat checkpoint ({mode:?}): {error}")
                });
            assert_eq!(installed.state_root, header.state_root);
        }

        // Without the archive, the flat key-values give the disk edge's state only.
        assert!(
            export_checkpoint_from_flat(&source, None, head.number, &dir.path().join("head"))
                .expect("export the head")
                .is_some()
        );
        assert!(
            export_checkpoint_from_flat(
                &source,
                None,
                head.number - 1,
                &dir.path().join("below-head")
            )
            .expect("export below the head")
            .is_none()
        );
    }
}

/// A checkpoint with one account, one slot or one code altered, or one for another block,
/// SHALL be refused, leaving the store without a head or a finished flat state.
#[tokio::test]
async fn bootstrap_refuses_tampered_account_storage_or_code() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let source = archive_node(&dir.path().join("source"), ArchiveMode::Full, None).await;
    let headers = build_chain(&source, 8).await;
    let header = headers.last().expect("a head").clone();
    let checkpoint = dir.path().join("checkpoint");
    export_checkpoint(&source, header.number, &checkpoint).expect("export checkpoint");
    let (accounts, storages, codes) = entries(&checkpoint);

    let encoded_accounts = |accounts: &[(H256, AccountState)]| -> Vec<(H256, Vec<u8>)> {
        accounts
            .iter()
            .map(|(hash, state)| (*hash, state.encode_to_vec()))
            .collect()
    };
    let encoded_storages = |storages: &[(H256, H256, U256)]| -> Vec<(H256, H256, Vec<u8>)> {
        storages
            .iter()
            .map(|(address, key, value)| (*address, *key, value.encode_to_vec()))
            .collect()
    };
    let raw_codes = |codes: &[(H256, Bytes)]| -> Vec<(H256, Vec<u8>)> {
        codes
            .iter()
            .map(|(hash, code)| (*hash, code.to_vec()))
            .collect()
    };

    let mut account_tampered = accounts.clone();
    let funded = account_tampered
        .iter_mut()
        .find(|(_, state)| !state.balance.is_zero())
        .expect("a funded account");
    funded.1.balance += U256::one();

    let mut storage_tampered = storages.clone();
    storage_tampered.first_mut().expect("a slot").2 += U256::one();

    let mut code_tampered = raw_codes(&codes);
    let first_code = code_tampered.first_mut().expect("a code");
    first_code.1[0] ^= 0xff;

    let cases = [
        (
            "account",
            encoded_accounts(&account_tampered),
            encoded_storages(&storages),
            raw_codes(&codes),
        ),
        (
            "storage",
            encoded_accounts(&accounts),
            encoded_storages(&storage_tampered),
            raw_codes(&codes),
        ),
        (
            "code",
            encoded_accounts(&accounts),
            encoded_storages(&storages),
            code_tampered,
        ),
    ];
    for (name, accounts, storages, codes) in cases {
        let tampered = dir.path().join(format!("tampered-{name}"));
        write_checkpoint(&tampered, header.clone(), accounts, storages, codes)
            .expect("write tampered checkpoint");
        let target = Store::new(
            dir.path().join(format!("target-{name}")),
            EngineType::RocksDB,
        )
        .expect("open target store");
        assert!(
            bootstrap_era_from_checkpoint(&target, &tampered, &header)
                .await
                .is_err(),
            "a checkpoint with a tampered {name} was installed"
        );
        assert_eq!(
            target.get_block_header(header.number).expect("read head"),
            None,
            "a refused checkpoint left a head"
        );
        assert!(
            !target
                .flatkeyvalue_fully_generated()
                .expect("read flat key-value marker"),
            "a refused checkpoint marked its flat state finished"
        );
    }

    // The untouched checkpoint is not the state of another block.
    let target = Store::new(dir.path().join("target-other"), EngineType::RocksDB)
        .expect("open target store");
    let other = headers.get(7).expect("an earlier block");
    assert!(
        bootstrap_era_from_checkpoint(&target, &checkpoint, other)
            .await
            .is_err(),
        "a checkpoint was installed as the state of another block"
    );
}

/// Accounts [`hot_chain`] creates in its first block, each with one slot: enough of them to
/// fall in most first nibbles of the hashed address.
fn spread_accounts() -> Vec<Address> {
    (1..=48u64)
        .map(|index| Address::from_low_u64_be(0x1000 + index))
        .collect()
}

/// Builds a chain of `blocks` blocks on `store`'s genesis and makes it canonical: the first
/// creates [`spread_accounts`] and deploys `CONTRACT`; every block then writes `CONTRACT`'s
/// first slot, one of three others in turn, and `ALICE`'s nonce, so each of those keys has an
/// entry of history in every block. Returns the headers, the genesis first.
async fn hot_chain(store: &Store, blocks: u64) -> Vec<BlockHeader> {
    let code = Code::from_bytecode(Bytes::from(vec![0x60, 0x02, 0x00]), &NativeCrypto);
    let empty = *EMPTY_KECCAK_HASH;
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis header");
    let mut headers = vec![genesis];
    for number in 1..=blocks {
        let mut updates = vec![
            update(
                CONTRACT,
                0,
                1,
                code.hash,
                (number == 1).then(|| code.clone()),
                &[(slot(1), number), (slot(2 + number % 3), number)],
            ),
            update(ALICE, 1_000, number, empty, None, &[]),
        ];
        if number == 1 {
            updates.extend(
                spread_accounts()
                    .into_iter()
                    .zip(1u64..)
                    .map(|(address, value)| {
                        update(address, value, 0, empty, None, &[(slot(1), value)])
                    }),
            );
        }
        let parent = headers.last().expect("a parent").clone();
        headers.push(add_synthetic_block(store, &parent, &updates));
    }
    make_canonical(store, &headers[1..]).await;
    headers
}

/// Checks the checkpoint in `dir` holds `kind` (accounts, storages or codes) in the files of
/// one written in shards: one for each first nibble some key of `keys` starts with, none for
/// the others, and no file of the whole layout.
fn assert_shard_files(dir: &Path, kind: &str, keys: impl Iterator<Item = H256>) {
    let nibbles: BTreeSet<u8> = keys.map(|key| key.0[0] >> 4).collect();
    let files: BTreeSet<u8> = (0..16u8)
        .filter(|nibble| dir.join(format!("{kind}_{nibble:x}.sst")).exists())
        .collect();
    assert_eq!(files, nibbles, "{kind} shards in {}", dir.display());
    assert!(
        !dir.join(format!("{kind}.sst")).exists(),
        "{kind} written whole in {}",
        dir.display()
    );
}

/// A checkpoint exported from the flat key-values SHALL be written in shards, one file per
/// first nibble that holds an entry and none for the others, and SHALL hold exactly what
/// walking the block's tries gives, at the disk edge and at blocks below it whose keys the
/// later blocks rewrote many times over: their history holds many entries past the one that
/// says what each key held at the block, which the scan seeks over. Installed on an empty
/// store, each SHALL hash to its block's state root.
#[tokio::test]
async fn flat_checkpoint_export_writes_shards_and_seeks_past_hot_history() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (source, archive) =
        archive_node_and_archive(&dir.path().join("source"), ArchiveMode::Full, None).await;
    let headers = hot_chain(&source, 24).await;
    // Every block's state on disk and in the archive: the head is the disk edge.
    source
        .commit_through_head()
        .await
        .expect("commit the chain to disk");
    let head = headers.last().expect("a head").clone();
    assert_eq!(
        source.disk_edge_block().expect("read the disk edge"),
        Some(head.number)
    );

    for header in [&headers[1], &headers[2], &headers[12], &head] {
        let number = header.number;
        let flat = dir.path().join(format!("flat-{number}"));
        let manifest = export_checkpoint_from_flat(&source, Some(&archive), number, &flat)
            .expect("export from the flat key-values")
            .unwrap_or_else(|| panic!("the flat key-values give block {number}"));
        let walked = dir.path().join(format!("walked-{number}"));
        let walked_manifest = export_checkpoint_from_tries(&source, number, &walked)
            .expect("export by walking the tries");
        assert_eq!(manifest, walked_manifest, "block {number}");
        let (accounts, storages, codes) = entries(&flat);
        assert_eq!(
            (accounts.clone(), storages.clone(), codes.clone()),
            entries(&walked),
            "block {number}"
        );
        assert!(
            accounts
                .iter()
                .map(|(hashed_address, _)| hashed_address.0[0] >> 4)
                .collect::<BTreeSet<_>>()
                .len()
                > 1,
            "block {number}'s accounts fall in one shard"
        );
        assert_shard_files(&flat, "accounts", accounts.iter().map(|(hash, _)| *hash));
        assert_shard_files(&flat, "storages", storages.iter().map(|(hash, _, _)| *hash));
        assert_shard_files(&flat, "codes", codes.iter().map(|(hash, _)| *hash));

        let target = Store::new(
            dir.path().join(format!("target-{number}")),
            EngineType::RocksDB,
        )
        .expect("open target store");
        let installed = bootstrap_era_from_checkpoint(&target, &flat, header)
            .await
            .unwrap_or_else(|error| panic!("install block {number}'s checkpoint: {error}"));
        assert_eq!(installed, manifest, "block {number}");
    }

    // Exporting again over a checkpoint written whole leaves only the shards' files.
    let reused = dir.path().join("walked-2");
    export_checkpoint_from_flat(&source, Some(&archive), head.number, &reused)
        .expect("export over a checkpoint written whole")
        .expect("the flat key-values give the head");
    let (accounts, _, _) = entries(&reused);
    assert_shard_files(&reused, "accounts", accounts.iter().map(|(hash, _)| *hash));
}

/// A checkpoint written whole, one file each for accounts, slots and codes, SHALL open, read
/// shard by shard, and install as one written in shards does; one holding files of both
/// layouts for one kind SHALL be refused.
#[tokio::test]
async fn a_checkpoint_written_whole_still_opens_and_installs() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (source, archive) =
        archive_node_and_archive(&dir.path().join("source"), ArchiveMode::Full, None).await;
    let headers = build_chain(&source, 8).await;
    source
        .commit_through_head()
        .await
        .expect("commit the chain to disk");
    let header = headers.last().expect("a head").clone();
    let sharded = dir.path().join("sharded");
    export_checkpoint_from_flat(&source, Some(&archive), header.number, &sharded)
        .expect("export from the flat key-values")
        .expect("the flat key-values give the head");
    let (accounts, storages, codes) = entries(&sharded);

    let write_whole = |out: &Path| {
        write_checkpoint(
            out,
            header.clone(),
            accounts
                .iter()
                .map(|(hash, state)| (*hash, state.encode_to_vec())),
            storages
                .iter()
                .map(|(address, key, value)| (*address, *key, value.encode_to_vec())),
            codes.iter().map(|(hash, code)| (*hash, code.to_vec())),
        )
        .expect("write a checkpoint whole")
    };
    let whole = dir.path().join("whole");
    write_whole(&whole);
    for kind in ["accounts", "storages", "codes"] {
        assert!(whole.join(format!("{kind}.sst")).exists(), "{kind}");
        assert!(
            (0..16u8).all(|nibble| !whole.join(format!("{kind}_{nibble:x}.sst")).exists()),
            "{kind}"
        );
    }
    assert_eq!(
        entries(&whole),
        (accounts.clone(), storages.clone(), codes.clone())
    );
    {
        let reader = CheckpointReader::open(&whole).expect("open the checkpoint");
        let mut by_nibble = Vec::new();
        for nibble in 0..16u8 {
            by_nibble.extend(
                reader
                    .codes_in_nibble(nibble)
                    .expect("read a shard's codes")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("read a shard's codes"),
            );
        }
        assert_eq!(by_nibble, codes);
    }
    let target =
        Store::new(dir.path().join("target"), EngineType::RocksDB).expect("open target store");
    let installed = bootstrap_era_from_checkpoint(&target, &whole, &header)
        .await
        .expect("install the checkpoint written whole");
    assert_eq!(installed.state_root, header.state_root);

    let mixed = dir.path().join("mixed");
    write_whole(&mixed);
    let shard = (0..16u8)
        .map(|nibble| format!("accounts_{nibble:x}.sst"))
        .find(|name| sharded.join(name).exists())
        .expect("an account shard");
    std::fs::copy(sharded.join(&shard), mixed.join(&shard)).expect("copy a shard");
    assert!(
        CheckpointReader::open(&mixed).is_err(),
        "a checkpoint holding both layouts was opened"
    );
}
