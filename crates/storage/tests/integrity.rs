//! Planted-corruption tests for the offline integrity checker.
//!
//! Each test builds a small but real database through the store's own write paths
//! (genesis state, flat key-value generation, blocks and a forkchoice update), checks
//! that the checker passes it, then damages it in one way and asserts the checker
//! names that damage. They double as a drift guard: when the storage layout changes,
//! either the clean database stops passing or a corruption stops being caught.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, Block, BlockBody, BlockHeader, Genesis, GenesisAccount},
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    EngineType, Store,
    api::tables::{
        ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BODIES, HEADERS,
        STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    },
    apply_prefix, hash_address, hash_key,
    integrity::{IntegrityOptions, IntegrityReport, Location, ProblemKind},
};
use ethrex_trie::Nibbles;

const ACCOUNTS: u64 = 300;

fn address(i: u64) -> Address {
    Address::from_low_u64_be(i + 1)
}

fn code_of(i: u64) -> Bytes {
    // A few distinct contracts, shared between accounts.
    Bytes::from(vec![0x60, (i % 4) as u8, 0x60, 0x00, 0x55, 0x00])
}

fn has_storage(i: u64) -> bool {
    i.is_multiple_of(3)
}

fn has_code(i: u64) -> bool {
    i.is_multiple_of(5)
}

fn genesis() -> Genesis {
    let mut alloc = BTreeMap::new();
    for i in 0..ACCOUNTS {
        let mut storage = BTreeMap::new();
        if has_storage(i) {
            for slot in 0..20u64 {
                storage.insert(U256::from(slot), U256::from(i * 1000 + slot + 1));
            }
        }
        alloc.insert(
            address(i),
            GenesisAccount {
                code: if has_code(i) {
                    code_of(i)
                } else {
                    Bytes::new()
                },
                storage,
                balance: U256::from(i + 1) * U256::from(10u64).pow(18.into()),
                nonce: i % 7,
            },
        );
    }
    Genesis {
        alloc,
        gas_limit: 30_000_000,
        ..Default::default()
    }
}

fn opts() -> IntegrityOptions {
    IntegrityOptions {
        workers: 4,
        progress_interval: None,
        ..Default::default()
    }
}

async fn wait_for_flat_tables(store: &Store) {
    store.generate_flatkeyvalue().unwrap();
    let started = Instant::now();
    while !store.flatkeyvalue_fully_generated().unwrap() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "flat key-value generation did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Genesis state, flat tables generated, and `blocks` empty blocks on top whose state
/// root is the genesis root (or a different one when `stale_state`, so the state on
/// disk belongs to genesis and the blocks must be re-executed).
async fn build_store_with(engine: EngineType, path: &str, blocks: u64, stale_state: bool) -> Store {
    let mut store = Store::new(path, engine).unwrap();
    let genesis = genesis();
    store.add_initial_state(genesis.clone()).await.unwrap();
    wait_for_flat_tables(&store).await;

    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let mut parent = genesis_header.clone();
    let mut canonical = Vec::new();
    for number in 1..=blocks {
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + 12,
            state_root: if stale_state {
                H256::repeat_byte(number as u8)
            } else {
                genesis_header.state_root
            },
            ..Default::default()
        };
        let block = Block::new(header.clone(), BlockBody::default());
        store.add_block(block).await.unwrap();
        canonical.push((number, header.hash()));
        parent = header;
    }
    if blocks > 0 {
        store
            .forkchoice_update(canonical, blocks, parent.hash(), None, None)
            .await
            .unwrap();
    }
    store
}

async fn build_store(blocks: u64) -> Store {
    build_store_with(EngineType::InMemory, "", blocks, false).await
}

fn check(store: &Store) -> IntegrityReport {
    store.check_integrity(&opts()).unwrap()
}

fn assert_clean(report: &IntegrityReport) {
    assert!(
        report.is_consistent(),
        "expected a consistent database:\n{report}"
    );
}

fn assert_caught(report: &IntegrityReport, kind: ProblemKind) {
    assert!(
        report.has(kind),
        "expected {kind:?} to be reported, got:\n{report}"
    );
}

fn hashed(i: u64) -> H256 {
    H256::from_slice(&hash_address(&address(i)))
}

fn account_flat_key(i: u64) -> Vec<u8> {
    Nibbles::from_bytes(hashed(i).as_bytes()).into_vec()
}

fn storage_flat_key(i: u64, slot: u64) -> Vec<u8> {
    let hashed_slot = hash_key(&H256::from_low_u64_be(slot));
    apply_prefix(Some(hashed(i)), Nibbles::from_bytes(&hashed_slot)).into_vec()
}

fn storage_node_key(i: u64, path: &[u8]) -> Vec<u8> {
    apply_prefix(Some(hashed(i)), Nibbles::from_hex(path.to_vec())).into_vec()
}

fn flip_last_byte(store: &Store, table: &'static str, key: Vec<u8>) {
    let mut value = store
        .read(table, key.clone())
        .unwrap()
        .expect("value to corrupt");
    let last = value.last_mut().unwrap();
    *last ^= 0x01;
    store.write(table, key, value).unwrap();
}

fn account_state(store: &Store, i: u64) -> AccountState {
    let raw = store
        .read(ACCOUNT_FLATKEYVALUE, account_flat_key(i))
        .unwrap()
        .unwrap();
    AccountState::decode(&raw).unwrap()
}

#[tokio::test]
async fn clean_database_passes() {
    let store = build_store(3).await;
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.stats.accounts, ACCOUNTS);
    assert_eq!(report.stats.flat_accounts, ACCOUNTS);
    assert_eq!(report.stats.storage_slots, 20 * ACCOUNTS.div_ceil(3));
    assert_eq!(report.stats.flat_storage_slots, report.stats.storage_slots);
    assert_eq!(report.stats.codes_verified, 4);
    assert_eq!(report.stats.blocks_checked, 4);
    assert_eq!(report.head.state_block, Some(3));
    assert_eq!(report.head.durable_head, Some(3));
}

#[tokio::test]
async fn accounts_only_and_range_options_pass_on_a_clean_database() {
    let store = build_store(0).await;
    let report = store
        .check_integrity(&IntegrityOptions {
            accounts_only: true,
            ..opts()
        })
        .unwrap();
    assert_clean(&report);
    assert_eq!(report.stats.storage_slots, 0);

    let report = store
        .check_integrity(&IntegrityOptions {
            account_range: Some((H256::zero(), H256::repeat_byte(0x7f))),
            ..opts()
        })
        .unwrap();
    assert_clean(&report);
    assert!(report.stats.accounts > 0 && report.stats.accounts < ACCOUNTS);
}

#[tokio::test]
async fn deleted_account_trie_node_is_caught() {
    let store = build_store(0).await;
    store.delete(ACCOUNT_TRIE_NODES, vec![3]).unwrap();
    let report = check(&store);
    assert_caught(&report, ProblemKind::MissingNode);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingNode
                && p.location == Location::AccountTrie { path: vec![3] }
                && p.expected.is_some())
    );
}

#[tokio::test]
async fn flipped_account_trie_node_is_caught() {
    let store = build_store(0).await;
    flip_last_byte(&store, ACCOUNT_TRIE_NODES, vec![5]);
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::NodeHashMismatch
                && p.location == Location::AccountTrie { path: vec![5] }
                && p.expected.is_some()
                && p.found.is_some()
                && p.expected != p.found)
    );
}

#[tokio::test]
async fn flipped_state_root_node_is_caught() {
    let store = build_store(1).await;
    flip_last_byte(&store, ACCOUNT_TRIE_NODES, vec![]);
    let report = check(&store);
    assert_caught(&report, ProblemKind::HeadStateUnavailable);
    assert!(report.has(ProblemKind::NodeHashMismatch) || report.has(ProblemKind::UndecodableNode));
}

#[tokio::test]
async fn deleted_storage_trie_node_is_caught() {
    let store = build_store(0).await;
    store
        .delete(STORAGE_TRIE_NODES, storage_node_key(3, &[]))
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingNode
                && p.location
                    == Location::StorageTrie {
                        account: hashed(3),
                        path: vec![]
                    })
    );
    // The flat storage of that account is still checked by the flat rebuild, and
    // agrees with the account's storage root.
    assert!(!report.has(ProblemKind::FlatStorageRootMismatch));
}

#[tokio::test]
async fn flipped_storage_trie_node_is_caught() {
    let store = build_store(0).await;
    // The storage root of account 6 is a branch; corrupt one of its children.
    let child = (0..16u8)
        .find(|n| {
            store
                .read(STORAGE_TRIE_NODES, storage_node_key(6, &[*n]))
                .unwrap()
                .is_some_and(|v| v.len() >= 32)
        })
        .expect("a hashed child of the storage root");
    flip_last_byte(&store, STORAGE_TRIE_NODES, storage_node_key(6, &[child]));
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::NodeHashMismatch
                && p.location
                    == Location::StorageTrie {
                        account: hashed(6),
                        path: vec![child]
                    })
    );
}

#[tokio::test]
async fn missing_bytecode_is_caught() {
    let store = build_store(0).await;
    let code_hash = account_state(&store, 5).code_hash;
    store
        .delete(ACCOUNT_CODES, code_hash.as_bytes().to_vec())
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingCode && p.expected == Some(code_hash))
    );
}

#[tokio::test]
async fn corrupt_bytecode_is_caught() {
    let store = build_store(0).await;
    let code_hash = account_state(&store, 10).code_hash;
    let other = Bytes::from_static(&[0x60, 0x2a, 0x00]);
    let mut value = Vec::new();
    other.encode(&mut value);
    store
        .write(ACCOUNT_CODES, code_hash.as_bytes().to_vec(), value)
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::CorruptCode
                && p.expected == Some(code_hash)
                && p.found == Some(H256(keccak_hash(&other))))
    );
}

#[tokio::test]
async fn flat_account_disagreeing_with_trie_is_caught() {
    let store = build_store(0).await;
    let mut state = account_state(&store, 7);
    state.balance += U256::one();
    store
        .write(
            ACCOUNT_FLATKEYVALUE,
            account_flat_key(7),
            state.encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::FlatValueMismatch
                && p.location == Location::Account { account: hashed(7) })
    );
    assert_caught(&report, ProblemKind::FlatStateRootMismatch);
}

#[tokio::test]
async fn missing_flat_account_is_caught() {
    let store = build_store(0).await;
    store
        .delete(ACCOUNT_FLATKEYVALUE, account_flat_key(8))
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::FlatMissingEntry
                && p.location == Location::Account { account: hashed(8) })
    );
    assert_caught(&report, ProblemKind::FlatStateRootMismatch);
}

#[tokio::test]
async fn extra_flat_account_is_caught() {
    let store = build_store(0).await;
    let ghost = H256::repeat_byte(0xab);
    store
        .write(
            ACCOUNT_FLATKEYVALUE,
            Nibbles::from_bytes(ghost.as_bytes()).into_vec(),
            AccountState::default().encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::FlatExtraEntry
                && p.location == Location::Account { account: ghost })
    );
    assert_caught(&report, ProblemKind::FlatStateRootMismatch);
}

#[tokio::test]
async fn flat_storage_disagreeing_with_trie_is_caught() {
    let store = build_store(0).await;
    store
        .write(
            STORAGE_FLATKEYVALUE,
            storage_flat_key(9, 4),
            U256::from(424242u64).encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert!(report.problems.iter().any(|p| p.kind == ProblemKind::FlatValueMismatch
        && matches!(p.location, Location::StorageSlot { account, .. } if account == hashed(9))));
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::FlatStorageRootMismatch
                && p.location == Location::Account { account: hashed(9) })
    );
}

#[tokio::test]
async fn orphan_flat_storage_is_caught() {
    let store = build_store(0).await;
    // Account 1 has no storage.
    store
        .write(
            STORAGE_FLATKEYVALUE,
            storage_flat_key(1, 0),
            U256::one().encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert!(report.problems.iter().any(|p| p.kind == ProblemKind::FlatExtraEntry
        && matches!(p.location, Location::StorageSlot { account, .. } if account == hashed(1))));
    assert_caught(&report, ProblemKind::FlatStorageRootMismatch);
}

#[tokio::test]
async fn missing_header_is_caught() {
    let store = build_store(3).await;
    let hash = store.get_block_header(2).unwrap().unwrap().hash();
    store.delete(HEADERS, hash.encode_to_vec()).unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingHeader
                && p.location == Location::Block { number: 2 }
                && p.expected == Some(hash))
    );
}

#[tokio::test]
async fn corrupt_header_is_caught() {
    let store = build_store(3).await;
    let hash = store.get_block_header(1).unwrap().unwrap().hash();
    flip_last_byte(&store, HEADERS, hash.encode_to_vec());
    let report = check(&store);
    assert!(report.problems.iter().any(
        |p| p.kind == ProblemKind::CorruptHeader && p.location == Location::Block { number: 1 }
    ));
}

#[tokio::test]
async fn non_canonical_header_on_canonical_number_is_caught() {
    let store = build_store(3).await;
    // Point canonical block 2 at a header that does not chain to block 1.
    let stray = BlockHeader {
        number: 2,
        parent_hash: H256::repeat_byte(0x11),
        ..Default::default()
    };
    store
        .add_block_header(stray.hash(), stray.clone())
        .await
        .unwrap();
    store
        .write(
            ethrex_storage::api::tables::CANONICAL_BLOCK_HASHES,
            2u64.to_le_bytes().to_vec(),
            stray.hash().encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert_caught(&report, ProblemKind::BrokenParentLink);
    // The stray hash has no block_numbers entry either.
    assert_caught(&report, ProblemKind::BlockNumberMismatch);
}

#[tokio::test]
async fn replay_gap_needs_bodies() {
    // The head's state is not on disk: the node re-executes blocks 1..=3 from genesis.
    let store = build_store_with(EngineType::InMemory, "", 3, true).await;
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.head.state_block, Some(0));

    let hash = store.get_block_header(2).unwrap().unwrap().hash();
    store.delete(BODIES, hash.encode_to_vec()).unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingBody
                && p.location == Location::Block { number: 2 })
    );
}

#[cfg(feature = "rocksdb")]
#[tokio::test]
async fn rocksdb_database_passes_and_catches_a_deleted_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    {
        let store = build_store_with(EngineType::RocksDB, path, 2, false).await;
        store.shutdown().await.unwrap();
    }
    // Reopen, as the crash-matrix tests do after a simulated crash.
    let store = Store::new(path, EngineType::RocksDB).unwrap();
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.stats.accounts, ACCOUNTS);

    store.delete(ACCOUNT_TRIE_NODES, vec![0xa]).unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingNode
                && p.location == Location::AccountTrie { path: vec![0xa] })
    );
}
