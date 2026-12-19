//! A block's changed-keys record lists the history entries the block wrote, and is read
//! only to roll the block back. Once a block is on disk and final, no restart and no deep
//! reorg can roll it back, so the archive drops the record. Every archived block must still
//! read and prove exactly as it did while it was live: from memtables, from compacted files,
//! and after a restart.

mod common;

use bytes::Bytes;
use common::{Snapshot, Tracked, add_synthetic_block, new_node, open_store, snapshot};
use ethrex_archive::ArchiveMode;
use ethrex_common::{
    Address, H160, H256, U256,
    types::{AccountInfo, AccountUpdate, BlockHeader, Code},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{ArchiveBackend, DB_COMMIT_THRESHOLD, Store, store::AccountProof};

/// Head of the chain. Each forkchoice update past the commit threshold commits one block.
const HEAD: u64 = DB_COMMIT_THRESHOLD as u64 + 40;
/// How far finality trails the head: blocks reach the disk already final, as on L1.
const FINALITY_LAG: u64 = 64;

/// EOA whose balance and nonce change in every block.
const A: Address = H160([0xa1; 20]);
/// Contract created at block 1: slot 1 is rewritten by every block, slot 2 is set by two
/// blocks of every three and cleared by the third.
const C: Address = H160([0xc3; 20]);

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn tracked() -> Tracked {
    Tracked {
        accounts: vec![A, C],
        slots: vec![(C, slot(1)), (C, slot(2))],
    }
}

fn updates_for(n: u64) -> Vec<AccountUpdate> {
    let a = AccountUpdate {
        info: Some(AccountInfo {
            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            balance: U256::from(n * 1_000),
            nonce: n,
        }),
        ..AccountUpdate::new(A)
    };
    let mut c = AccountUpdate::new(C);
    if n == 1 {
        // PUSH1 1, PUSH1 0, SSTORE, STOP
        let code = Code::from_bytecode(
            Bytes::from(vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00]),
            &NativeCrypto,
        );
        c.info = Some(AccountInfo {
            code_hash: code.hash,
            balance: U256::zero(),
            nonce: 1,
        });
        c.code = Some(code);
    }
    c.added_storage.insert(slot(1), U256::from(n));
    let slot_2 = if n.is_multiple_of(3) {
        U256::zero()
    } else {
        U256::from(n)
    };
    c.added_storage.insert(slot(2), slot_2);
    vec![a, c]
}

/// A block as it read and proved while it was live.
struct Recorded {
    header: BlockHeader,
    snapshot: Snapshot,
    proof: AccountProof,
}

async fn record(store: &Store, header: BlockHeader) -> Recorded {
    let view = store
        .state_view(header.state_root)
        .expect("open live view")
        .expect("block state is live right after it is added");
    let snapshot = snapshot(&view, &tracked());
    let proof = store
        .get_account_proof(header.state_root, C, &[slot(1), slot(2)])
        .await
        .expect("live proof")
        .expect("live proof available");
    Recorded {
        header,
        snapshot,
        proof,
    }
}

/// Makes `headers` canonical up to the last one with `finalized` final, and waits for the
/// commit that triggers.
async fn advance(store: &Store, headers: &[BlockHeader], finalized: u64) {
    let head = headers.last().expect("at least one header");
    let canonical = headers[..headers.len() - 1]
        .iter()
        .map(|header| (header.number, header.hash()))
        .collect();
    store
        .forkchoice_update(canonical, head.number, head.hash(), None, Some(finalized))
        .await
        .expect("forkchoice update");
    store
        .wait_for_persistence_idle()
        .await
        .expect("wait for persistence");
}

/// Reads and proves every block up to the disk edge `edge`, from the archive below it, and
/// checks it against what was recorded while it was live.
async fn check_every_block(store: &Store, chain: &[Recorded], edge: u64) {
    for block in &chain[..=edge as usize] {
        let n = block.header.number;
        let root = block.header.state_root;
        let view = store
            .state_view_at(n, root)
            .expect("open view")
            .unwrap_or_else(|| panic!("block {n} readable"));
        assert_eq!(view.is_historical(), n < edge, "block {n}");
        assert_eq!(snapshot(&view, &tracked()), block.snapshot, "block {n}");
        let proof = store
            .get_account_proof_at(n, root, C, &[slot(1), slot(2)])
            .await
            .expect("historical proof")
            .unwrap_or_else(|| panic!("block {n} provable"));
        assert_eq!(proof.proof, block.proof.proof, "block {n} account nodes");
        assert_eq!(proof.account, block.proof.account, "block {n} account");
        for (actual, expected) in proof.storage_proof.iter().zip(&block.proof.storage_proof) {
            assert_eq!(actual.value, expected.value, "block {n} slot");
            assert_eq!(actual.proof, expected.proof, "block {n} slot nodes");
        }
        let (account, values) = common::verify_account_proof(root, C, &proof);
        assert_eq!(account, block.proof.account, "block {n} proven account");
        let expected: Vec<U256> = block
            .proof
            .storage_proof
            .iter()
            .map(|slot| slot.value)
            .collect();
        assert_eq!(values, expected, "block {n} proven slots");
    }
}

/// Blocks committed under finality SHALL lose their changed-keys records up to the disk
/// edge before each commit, and every archived block SHALL keep reading and proving as it
/// did live, before and after compaction, and after a restart reconciles the archive.
#[tokio::test(flavor = "multi_thread")]
async fn final_blocks_drop_their_changes_records_and_still_read_and_prove() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis stored");
    let mut chain = vec![record(&store, genesis).await];
    let mut headers: Vec<BlockHeader> = Vec::new();
    for n in 1..=HEAD {
        let parent = chain[(n - 1) as usize].header.clone();
        let header = add_synthetic_block(&store, &parent, &updates_for(n));
        chain.push(record(&store, header.clone()).await);
        headers.push(header);
        advance(&store, &headers, n.saturating_sub(FINALITY_LAG)).await;
    }

    let edge = store
        .disk_edge_block()
        .expect("read disk edge")
        .expect("state committed");
    assert_eq!(edge, HEAD - DB_COMMIT_THRESHOLD as u64);
    // Every block reached the disk final, with the journal empty: each commit dropped the
    // records up to the disk edge before it.
    assert_eq!(
        archive.changes_pruned_upto().expect("read pruning line"),
        Some(edge - 1)
    );
    assert_eq!(
        store
            .lowest_state_history_block_number()
            .expect("lowest entry"),
        None,
        "final blocks are committed without journal entries"
    );
    check_every_block(&store, &chain, edge).await;
    archive.flush_and_compact().expect("flush and compact");
    check_every_block(&store, &chain, edge).await;

    // A restart reconciles the archive to the disk edge without rolling anything back.
    store.shutdown().await.expect("shut down");
    drop(store);
    drop(archive);
    let (store, archive) = open_store(dir.path(), ArchiveMode::Full);
    assert_eq!(
        archive.changes_pruned_upto().expect("read pruning line"),
        Some(edge - 1)
    );
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(edge)
    );
    check_every_block(&store, &chain, edge).await;
}
