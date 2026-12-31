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
    constants::DEFAULT_OMMERS_HASH,
    types::{
        AccountState, Block, BlockBody, BlockHeader, Genesis, GenesisAccount,
        compute_transactions_root,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    EngineType, Store,
    api::tables::{
        ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BLOCK_NUMBERS, BODIES,
        CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS, MISC_VALUES, STATE_HISTORY,
        STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    },
    apply_prefix, hash_address, hash_key,
    integrity::{IntegrityOptions, IntegrityReport, Location, ProblemKind},
    journal::JournalEntry,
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
    if !store.is_inline_merkle_v2() {
        wait_for_flat_tables(&store).await;
    }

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
            transactions_root: compute_transactions_root(&[], &NativeCrypto),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            ..Default::default()
        };
        let block = Block::new(header.clone(), BlockBody::default());
        store.add_block(block).await.unwrap();
        canonical.push((number, header.hash()));
        parent = header;
    }
    if blocks > 0 && store.is_inline_merkle_v2() {
        // As after a crash: the blocks are stored, and the state is still that of genesis.
        for (number, hash) in canonical {
            store
                .write(
                    CANONICAL_BLOCK_HASHES,
                    number.to_le_bytes().to_vec(),
                    hash.encode_to_vec(),
                )
                .unwrap();
        }
        store
            .write(
                CHAIN_DATA,
                vec![ChainDataIndexByte::LATEST],
                blocks.to_le_bytes().to_vec(),
            )
            .unwrap();
    } else if blocks > 0 {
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

/// An `account_codes` value: the bytecode, then its JUMPDEST bitmap.
fn code_row(code: &Bytes, bitmap: &[u8]) -> Vec<u8> {
    let mut value = Vec::new();
    code.encode(&mut value);
    Bytes::copy_from_slice(bitmap).encode(&mut value);
    value
}

/// `CHAIN_DATA` keys, as the RLP encoding of `ChainDataIndex as u8`.
struct ChainDataIndexByte;
impl ChainDataIndexByte {
    const EARLIEST: u8 = 1;
    const LATEST: u8 = 4;
    const SAFE: u8 = 3;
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
    // Four contracts, and the empty bytecode every account without code shares.
    assert_eq!(report.stats.codes_verified, 5);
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
    let value = code_row(&other, &[]);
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

/// Deleting an account or clearing its storage leaves its flat storage rows and
/// storage trie nodes on disk, and reads skip them: that is not damage.
#[tokio::test]
async fn storage_left_by_deleted_accounts_is_tolerated() {
    let store = build_store(0).await;
    // Account 1 has no storage; an account that never existed has none either.
    let gone = H256::repeat_byte(0x77);
    for (key, value) in [
        (storage_flat_key(1, 0), U256::one().encode_to_vec()),
        (
            apply_prefix(Some(gone), Nibbles::from_bytes(&[0x11; 32])).into_vec(),
            U256::one().encode_to_vec(),
        ),
    ] {
        store.write(STORAGE_FLATKEYVALUE, key, value).unwrap();
    }
    store
        .write(STORAGE_TRIE_NODES, storage_node_key(1, &[]), vec![0xc0])
        .unwrap();
    store
        .write(
            STORAGE_TRIE_NODES,
            apply_prefix(Some(gone), Nibbles::from_hex(vec![3])).into_vec(),
            vec![0xc0],
        )
        .unwrap();
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.stats.leftover_flat_storage, 2);
    assert_eq!(report.stats.leftover_storage_nodes, 2);
    // The flat root rebuild skips them as well when it runs alone.
    let report = store
        .check_integrity(&IntegrityOptions {
            trie: false,
            ..opts()
        })
        .unwrap();
    assert_clean(&report);
    assert_eq!(report.stats.leftover_flat_storage, 2);
}

/// A flat storage row the live storage trie does not hold is served by reads: what
/// recreating a deleted account with storage brings back.
#[tokio::test]
async fn stale_flat_storage_under_a_live_trie_is_caught() {
    let store = build_store(0).await;
    // Account 0 has slots 0..20; slot 500 is not one of them.
    store
        .write(
            STORAGE_FLATKEYVALUE,
            storage_flat_key(0, 500),
            U256::one().encode_to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert!(report.problems.iter().any(|p| p.kind == ProblemKind::StaleFlatStorage
        && matches!(p.location, Location::StorageSlot { account, .. } if account == hashed(0))));
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::FlatStorageRootMismatch
                && p.location == Location::Account { account: hashed(0) })
    );
    assert_eq!(report.stats.leftover_flat_storage, 0);
}

/// Removing a key never deletes the nodes under the branch it collapses, so dead
/// nodes inside a live trie are normal: counted, not reported.
#[tokio::test]
async fn unreachable_trie_nodes_are_counted() {
    let store = build_store(0).await;
    // 300 accounts make an account trie three or four levels deep, and 20 slots a
    // storage trie two deep: nothing hangs ten nibbles down.
    let deep = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    store
        .write(ACCOUNT_TRIE_NODES, deep.clone(), vec![0xc0])
        .unwrap();
    store
        .write(STORAGE_TRIE_NODES, storage_node_key(0, &deep), vec![0xc0])
        .unwrap();
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.stats.unreachable_trie_nodes, 2);
    assert_eq!(report.stats.leftover_storage_nodes, 0);
}

#[tokio::test]
async fn malformed_keys_are_caught() {
    let store = build_store(0).await;
    // Sorts after every valid key: no range walk reaches it.
    store
        .write(ACCOUNT_FLATKEYVALUE, vec![0x20; 65], vec![0x01])
        .unwrap();
    // Inside the key range, but an impossible nibble.
    let mut bad = account_flat_key(4);
    bad[10] = 0x1f;
    store.write(ACCOUNT_FLATKEYVALUE, bad, vec![0x01]).unwrap();
    // A storage node key without the separator.
    let mut bad = storage_node_key(0, &[1]);
    bad[65] = 0x03;
    store.write(STORAGE_TRIE_NODES, bad, vec![0xc0]).unwrap();
    let report = check(&store);
    let malformed = report
        .problems
        .iter()
        .filter(|p| p.kind == ProblemKind::MalformedKey)
        .count();
    assert_eq!(malformed, 3, "{report}");
    // The flat rebuild alone reports them too, without walking off the valid nibbles.
    let report = store
        .check_integrity(&IntegrityOptions {
            trie: false,
            ..opts()
        })
        .unwrap();
    assert_caught(&report, ProblemKind::MalformedKey);
}

#[tokio::test]
async fn wrong_jumpdest_bitmap_is_caught() {
    let store = build_store(0).await;
    let code_hash = account_state(&store, 10).code_hash;
    // The fixture's bytecode has no JUMPDEST; claim offset 0 is one.
    store
        .write(
            ACCOUNT_CODES,
            code_hash.as_bytes().to_vec(),
            code_row(&code_of(10), &[0x01]),
        )
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::CorruptCode
                && p.location == Location::Code { code_hash }
                && p.detail.contains("JUMPDEST"))
    );
}

#[tokio::test]
async fn unreferenced_corrupt_bytecode_is_caught() {
    let store = build_store(0).await;
    let key = H256::repeat_byte(0x42);
    store
        .write(
            ACCOUNT_CODES,
            key.as_bytes().to_vec(),
            code_row(&Bytes::from_static(&[0x00]), &[]),
        )
        .unwrap();
    store
        .write(ACCOUNT_CODES, vec![0x42; 5], code_row(&Bytes::new(), &[]))
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::CorruptCode
                && p.location == Location::Code { code_hash: key })
    );
    assert_caught(&report, ProblemKind::MalformedKey);
}

/// Forkchoice records the head before the buffered blocks flush. After a crash the
/// canonical entries above the flushed marker can point at headers that never reached
/// disk; startup rewinds below them, so the checker must not call them damage.
#[tokio::test]
async fn gaps_above_the_durable_head_are_notes() {
    let store = build_store(4).await;
    let header = |n: u64| store.get_block_header(n).unwrap().unwrap();
    let (h3, h4) = (header(3).hash(), header(4).hash());
    store
        .write(
            MISC_VALUES,
            b"bodies_flushed_upto".to_vec(),
            2u64.to_le_bytes().to_vec(),
        )
        .unwrap();
    store.delete(HEADERS, h4.encode_to_vec()).unwrap();
    store.delete(BLOCK_NUMBERS, h3.encode_to_vec()).unwrap();
    store
        .write(
            CHAIN_DATA,
            vec![ChainDataIndexByte::SAFE],
            4u64.to_le_bytes().to_vec(),
        )
        .unwrap();
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.head.durable_head, Some(2));
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("above durable head 2"))
    );
    assert!(report.notes.iter().any(|n| n.contains("safe block 4")));

    // At or below the durable head the same damage is reported.
    store
        .delete(BLOCK_NUMBERS, header(2).hash().encode_to_vec())
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::BlockNumberMismatch
                && p.location == Location::Block { number: 2 })
    );
}

/// Blocks 1..=3 have state roots that are not on disk; block 4, journaled above the
/// head, has the one that is. `earliest = 1` keeps the walk from reaching genesis,
/// so only adopting block 4 explains the state on disk.
async fn store_with_journal_tip(link_to_head: bool) -> Store {
    let store = build_store_with(EngineType::InMemory, "", 3, true).await;
    let genesis_root = store.get_block_header(0).unwrap().unwrap().state_root;
    let head = store.get_block_header(3).unwrap().unwrap();
    let tip = BlockHeader {
        parent_hash: if link_to_head {
            head.hash()
        } else {
            H256::repeat_byte(0x99)
        },
        number: 4,
        timestamp: head.timestamp + 12,
        gas_limit: head.gas_limit,
        state_root: genesis_root,
        ..Default::default()
    };
    store
        .add_block_header(tip.hash(), tip.clone())
        .await
        .unwrap();
    store
        .write(
            STATE_HISTORY,
            4u64.to_be_bytes().to_vec(),
            journal_entry(tip.hash()),
        )
        .unwrap();
    store
        .write(
            CHAIN_DATA,
            vec![ChainDataIndexByte::EARLIEST],
            1u64.to_le_bytes().to_vec(),
        )
        .unwrap();
    store
}

fn journal_entry(block_hash: H256) -> Vec<u8> {
    JournalEntry {
        block_hash,
        parent_state_root: H256::zero(),
        account_trie_diff: vec![],
        storage_trie_diff: vec![],
        account_flat_diff: vec![],
        storage_flat_diff: vec![],
    }
    .encode()
}

#[tokio::test]
async fn journal_tip_is_adopted_only_when_it_chains_to_the_head() {
    let store = store_with_journal_tip(true).await;
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.head.state_block, Some(4));
    assert_eq!(report.stats.journal_entries, 1);

    let store = store_with_journal_tip(false).await;
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::HeadStateUnavailable
                && p.detail.contains("does not extend head 3"))
    );
}

#[tokio::test]
async fn corrupt_journal_entries_are_caught() {
    let store = build_store(3).await;
    let h1 = store.get_block_header(1).unwrap().unwrap().hash();
    // An entry that does not decode, and one whose block is not the one its key says.
    store
        .write(STATE_HISTORY, 2u64.to_be_bytes().to_vec(), vec![0x01, 0x02])
        .unwrap();
    store
        .write(
            STATE_HISTORY,
            3u64.to_be_bytes().to_vec(),
            journal_entry(h1),
        )
        .unwrap();
    let report = check(&store);
    for number in [2, 3] {
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.kind == ProblemKind::CorruptJournal
                    && p.location == Location::Block { number }),
            "{report}"
        );
    }
}

#[tokio::test]
async fn corrupt_replay_body_is_caught() {
    let store = build_store_with(EngineType::InMemory, "", 3, true).await;
    let hash = store.get_block_header(2).unwrap().unwrap().hash();
    store
        .write(BODIES, hash.encode_to_vec(), vec![0xc1, 0x05])
        .unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::CorruptBody
                && p.location == Location::Block { number: 2 })
    );
}

/// A body that decodes, but of another block.
#[tokio::test]
async fn a_replay_body_of_another_block_is_caught() {
    use ethrex_common::types::{EIP1559Transaction, Transaction};
    let ommer = BlockHeader::default();
    let transaction = Transaction::EIP1559Transaction(EIP1559Transaction::default());
    for body in [
        BlockBody {
            transactions: vec![transaction],
            ..Default::default()
        },
        BlockBody {
            ommers: vec![ommer],
            ..Default::default()
        },
        BlockBody {
            withdrawals: Some(vec![]),
            ..Default::default()
        },
    ] {
        let store = build_store_with(EngineType::InMemory, "", 3, true).await;
        let hash = store.get_block_header(2).unwrap().unwrap().hash();
        store
            .write(BODIES, hash.encode_to_vec(), body.encode_to_vec())
            .unwrap();
        let report = check(&store);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.kind == ProblemKind::CorruptBody
                    && p.location == Location::Block { number: 2 }
                    && p.detail.contains("commits to")),
            "{report}"
        );
    }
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

/// Snap sync writes headers in batches, on a blocking thread and apart from the bodies. The checker SHALL
/// accept such a chain, and notice a header of the batch that got lost.
#[tokio::test]
async fn headers_written_as_a_batch_are_checked() {
    let store = build_store(0).await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let mut parent = genesis_header.clone();
    let mut headers = Vec::new();
    for number in 1..=4 {
        parent = BlockHeader {
            parent_hash: parent.hash(),
            number,
            gas_limit: parent.gas_limit,
            timestamp: parent.timestamp + 12,
            state_root: genesis_header.state_root,
            ..Default::default()
        };
        headers.push(parent.clone());
    }
    store.add_block_headers(headers.clone()).await.unwrap();
    for header in &headers {
        store
            .add_block_body(header.hash(), BlockBody::default())
            .await
            .unwrap();
    }
    let canonical = headers.iter().map(|h| (h.number, h.hash())).collect();
    store
        .forkchoice_update(canonical, 4, parent.hash(), None, None)
        .await
        .unwrap();
    let report = check(&store);
    assert_clean(&report);
    assert_eq!(report.stats.blocks_checked, 5);

    let lost = headers[1].hash();
    store.delete(HEADERS, lost.encode_to_vec()).unwrap();
    let report = check(&store);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::MissingHeader
                && p.location == Location::Block { number: 2 }
                && p.expected == Some(lost)),
        "{report}"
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
async fn corrupt_latest_canonical_header_with_flushed_marker_is_caught() {
    let store = build_store(3).await;
    store
        .write(
            MISC_VALUES,
            b"bodies_flushed_upto".to_vec(),
            3u64.to_le_bytes().to_vec(),
        )
        .unwrap();
    let hash = store.get_block_header(3).unwrap().unwrap().hash();
    flip_last_byte(&store, HEADERS, hash.encode_to_vec());

    let report = check(&store);
    assert_eq!(report.head.durable_head, Some(3), "{report}");
    assert_eq!(report.total_problems, 1, "{report}");
    assert!(
        report.problems.iter().any(|p| {
            p.kind == ProblemKind::CorruptHeader
                && p.location == Location::Block { number: 3 }
                && p.expected == Some(hash)
        }),
        "{report}"
    );

    let head_only = store
        .check_integrity(&IntegrityOptions {
            chain: false,
            ..opts()
        })
        .unwrap();
    assert_eq!(head_only.head.durable_head, Some(3), "{head_only}");
    assert_eq!(head_only.total_problems, 1, "{head_only}");
    assert!(
        head_only.problems.iter().any(|p| {
            p.kind == ProblemKind::CorruptHeader
                && p.location == Location::Block { number: 3 }
                && p.expected == Some(hash)
        }),
        "{head_only}"
    );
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
            CANONICAL_BLOCK_HASHES,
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

/// History checksums are computed eight bytes at a time. One changed bit must be found wherever it
/// falls in such a group, and in the bytes left over after the last one.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn a_flipped_bit_in_any_byte_of_a_history_record_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let header = {
        let store = build_store_with(EngineType::EthrexDbPureRust, path, 3, false).await;
        let header = store.get_block_header(2).unwrap().unwrap().encode_to_vec();
        store.shutdown().await.unwrap();
        header
    };
    let check = || ethrex_storage::integrity::check_history_read_only(dir.path(), &opts());
    assert!(check().unwrap().is_consistent());
    let segment = dir.path().join("chain_history/seg-000000.dat");
    let intact = std::fs::read(&segment).unwrap();
    let start = intact
        .windows(header.len())
        .position(|window| window == header)
        .expect("the header of block 2 in the first segment");
    // A whole group and one byte more at the start, and a group and the left-over bytes at the end.
    let end = start + header.len();
    for (at, bit) in (start..start + 9).chain(end - 15..end).zip((0..8).cycle()) {
        let mut damaged = intact.clone();
        damaged[at] ^= 1 << bit;
        std::fs::write(&segment, &damaged).unwrap();
        // The checksum has to find it: the hash of the header would too, but not every record
        // has one.
        let found = check().map(|report| report.problems);
        assert!(
            matches!(&found, Err(error) if error.to_string().contains("CRC32C mismatch")),
            "the checksum misses bit {bit} of byte {}: {found:?}",
            at - start
        );
    }
    std::fs::write(&segment, &intact).unwrap();
    assert!(check().unwrap().is_consistent());
}

/// The state is that of genesis, so block 1 is executed again on start, also if it changes nothing. Its
/// state root is the same, and does not hide a wrong body.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn a_wrong_body_of_an_empty_block_after_the_durable_one_is_found() {
    use ethrex_common::types::{EIP1559Transaction, Transaction};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let hash = {
        let store = build_store_with(EngineType::EthrexDbPureRust, path, 3, false).await;
        let durable = store.inline_merkle_v2_durable_head_block().unwrap();
        assert_eq!(durable.0, 0);
        let hash = store.get_block_header(1).unwrap().unwrap().hash();
        store.shutdown().await.unwrap();
        hash
    };
    let check = |deep| {
        let opts = IntegrityOptions { deep, ..opts() };
        ethrex_storage::integrity::check_history_read_only(dir.path(), &opts).unwrap()
    };
    for deep in [false, true] {
        let report = check(deep);
        assert_clean(&report);
        assert_eq!(report.head.state_block, Some(0));
    }
    let body = BlockBody {
        transactions: vec![Transaction::EIP1559Transaction(
            EIP1559Transaction::default(),
        )],
        ..Default::default()
    };
    {
        let store = Store::new(path, EngineType::EthrexDbPureRust).unwrap();
        store
            .write(BODIES, hash.encode_to_vec(), body.encode_to_vec())
            .unwrap();
        store.shutdown().await.unwrap();
    }
    for deep in [false, true] {
        let report = check(deep);
        assert!(
            report.problems.iter().any(|p| {
                p.kind == ProblemKind::CorruptBody && p.location == Location::Block { number: 1 }
            }),
            "{report}"
        );
    }
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn pure_database_passes_and_rejects_truncated_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    {
        let mut store = Store::new(path, EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        store.shutdown().await.unwrap();
    }
    // `ethrex check-db` opens it read-only and leaves every file as it was.
    let files = || {
        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let meta = e.metadata().unwrap();
                (e.file_name(), meta.len(), meta.modified().unwrap())
            })
            .collect();
        files.sort();
        files
    };
    let before = files();
    let report = ethrex_storage::integrity::check_history_read_only(dir.path(), &opts()).unwrap();
    assert_clean(&report);
    assert_eq!(files(), before, "the read-only check wrote to the database");
    let missing = dir.path().join("missing");
    assert!(ethrex_storage::integrity::check_history_read_only(&missing, &opts()).is_err());
    assert!(!missing.exists(), "the read-only check created a database");

    // Reopen, as the crash-matrix tests do after a simulated crash.
    let store = Store::new(path, EngineType::EthrexDbPureRust).unwrap();
    let report = check(&store);
    assert_clean(&report);
    store.shutdown().await.unwrap();
    drop(store);
    std::fs::write(dir.path().join("ethrexdb.dat"), b"truncated").unwrap();
    assert!(ethrex_storage::integrity::check_history_read_only(dir.path(), &opts()).is_err());
}

/// Stored hashes of subtrees decide the roots of later blocks. A wrong one, in a page with a valid
/// checksum, leaves the state root as it is, so only the deep check finds it.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn the_deep_check_compares_stored_subtree_hashes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store =
            Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        store.shutdown().await.unwrap();
    }
    let check = |deep| {
        let opts = IntegrityOptions { deep, ..opts() };
        ethrex_storage::integrity::check_history_read_only(dir.path(), &opts)
    };
    let report = check(true).unwrap();
    assert_clean(&report);
    let note = |note: &&String| note.contains("stored subtree hashes");
    let note = report.notes.iter().find(note).expect("a note");
    assert!(note.contains(&format!("{ACCOUNTS} accounts")), "{note}");

    let state = dir.path().join("ethrexdb.dat");
    let clean = std::fs::read(&state).unwrap();
    let mut only_deep = 0;
    for at in (2 * ethrexdb::PAGE_SIZE..clean.len()).step_by(61) {
        let mut damaged = clean.clone();
        let start = at - at % ethrexdb::PAGE_SIZE;
        if at - start < 64 {
            continue;
        }
        damaged[at] ^= 1;
        let page: &mut [u8; ethrexdb::PAGE_SIZE] = (&mut damaged
            [start..start + ethrexdb::PAGE_SIZE])
            .try_into()
            .unwrap();
        let crc = ethrexdb::page::page_crc32c(page, 8);
        page[8..12].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(&state, damaged).unwrap();
        if check(false).is_ok_and(|report| report.problems.is_empty())
            && let Err(err) = check(true)
        {
            only_deep += usize::from(err.to_string().contains("wrong state data"));
        }
        if only_deep == 3 {
            break;
        }
    }
    assert!(only_deep > 0, "no stored hash was compared");
}

/// What the default check does not read: a page of the state file that nothing uses, and a record of
/// the chain history.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn the_deep_check_reads_the_whole_database() {
    use ethrex_storage::api::tables::RECEIPTS_V2;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store =
            Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        // Values this long go to a segment.
        store
            .write(RECEIPTS_V2, vec![5; 40], vec![0xab; 1_000])
            .unwrap();
        store.shutdown().await.unwrap();
    }
    let check = |deep| {
        let opts = IntegrityOptions { deep, ..opts() };
        ethrex_storage::integrity::check_history_read_only(dir.path(), &opts)
    };
    assert_clean(&check(false).unwrap());
    let report = check(true).unwrap();
    assert_clean(&report);
    assert!(report.notes.iter().any(|note| note.contains("CRC32C")));

    let segment = dir.path().join("chain_history/seg-000000.dat");
    let clean = std::fs::read(&segment).unwrap();
    let at = clean.windows(100).position(|w| w == [0xab; 100]).unwrap();
    let mut damaged = clean.clone();
    damaged[at + 500] ^= 1;
    std::fs::write(&segment, damaged).unwrap();
    assert_clean(&check(false).unwrap());
    assert!(check(true).is_err(), "accepted a damaged record");
    std::fs::write(&segment, clean).unwrap();
    assert_clean(&check(true).unwrap());

    // Every page after the two roots, unless it is free.
    let state = dir.path().join("ethrexdb.dat");
    let clean = std::fs::read(&state).unwrap();
    let (mut found, mut found_deep) = (0, 0);
    for page in (2 * 4_096..clean.len()).step_by(4_096) {
        let mut damaged = clean.clone();
        damaged[page + 2_000] ^= 1;
        std::fs::write(&state, damaged).unwrap();
        found += usize::from(check(false).is_err());
        found_deep += usize::from(check(true).is_err());
    }
    std::fs::write(&state, clean).unwrap();
    assert_clean(&check(true).unwrap());
    println!("found {found} and {found_deep}");
    assert!(found > 0 && found_deep >= found);
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn offline_check_rejects_corrupt_or_missing_contract_code() {
    for remove in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store =
                Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(genesis()).await.unwrap();
            store.shutdown().await.unwrap();
        }
        let check = || ethrex_storage::integrity::check_history_read_only(dir.path(), &opts());
        assert_clean(&check().unwrap());
        let index = dir.path().join("ethrexdb.code.cidx");
        // A stale acceleration index is disposable. The read-only opener must
        // recover from the records without repairing the file or masking damage.
        std::fs::write(&index, b"stale index").unwrap();
        assert_clean(&check().unwrap());
        assert_eq!(std::fs::read(&index).unwrap(), b"stale index");
        let slab = dir.path().join("ethrexdb.code");
        if remove {
            std::fs::remove_file(slab).unwrap();
        } else {
            let mut data = std::fs::read(&slab).unwrap();
            *data.last_mut().unwrap() ^= 1;
            std::fs::write(slab, data).unwrap();
        }
        assert!(check().is_err(), "accepted damaged code (missing={remove})");
    }
}
