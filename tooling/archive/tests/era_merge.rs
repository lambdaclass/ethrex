//! Three eras of one chain run on their own and merged, against a store that ran the whole
//! chain: the merged node serves every block's state, proofs, header, body and receipts as
//! that store does.

mod common;

use std::sync::Arc;

use common::{
    eras::{
        BLOCKHASH_CONTRACT, HEAD, READ_BACK, assert_serves_as_reference, build_reference, era_dirs,
        era_node_in, genesis, run_era_in, tracked,
    },
    sender_address, sender_key,
};
use ethrex_archive::{
    ArchiveMode, HistorySchema, RocksDbArchiveStore,
    era_parallel::{EraDoneManifest, check_era_seams, merge_eras},
};
use ethrex_common::{H256, U256};
use ethrex_storage::{ArchiveBackend, EngineType, Store, StoreConfig, store::AccountProof};

/// The blocks the eras end at.
const ERA_ENDS: [u64; 3] = [8, 16, HEAD];

/// An account proof's parts, comparable.
type ProofParts = (
    Vec<Vec<u8>>,
    Option<ethrex_common::types::AccountState>,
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

/// Three eras merged SHALL make a node that serves every block of the chain, the seams
/// included, as the store that ran the whole chain does: the state, account and storage
/// proofs, and each block's header, body and receipts. With full and sparse archives, in
/// either history key layout.
#[tokio::test(flavor = "multi_thread")]
async fn merged_eras_match_the_whole_chain() {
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

        let mut eras = Vec::new();
        let mut start = 0;
        for (index, end) in ERA_ENDS.into_iter().enumerate() {
            let era_dir = dir.path().join(format!("era{index}"));
            let done = run_era_in(
                &era_dir,
                mode,
                stride,
                &genesis,
                &reference,
                &headers,
                &blocks,
                (start, end),
                schema,
            )
            .await;
            assert_eq!((done.start_block, done.end_block), (start, end));
            assert_eq!(done.end_state_root, headers[end as usize].state_root);
            eras.push(era_dirs(&era_dir));
            start = end;
        }

        // Eras out of order, or into a directory that exists, do not merge.
        let reversed: Vec<_> = eras.iter().rev().cloned().collect();
        let refused = era_dirs(&dir.path().join("refused"));
        assert!(
            merge_eras(&reversed, &refused, open_store).await.is_err(),
            "eras out of order merged"
        );
        std::fs::create_dir_all(&refused.db).expect("create directory");
        assert!(
            merge_eras(&eras, &refused, open_store).await.is_err(),
            "eras merged into a directory that exists"
        );

        let merged_dirs = era_dirs(&dir.path().join("merged"));
        let report = merge_eras(&eras, &merged_dirs, open_store)
            .await
            .expect("merge the eras");
        assert_eq!(
            (
                report.lowest_block,
                report.highest_block,
                report.eras_merged
            ),
            (0, HEAD, ERA_ENDS.len())
        );
        assert!(report.archive_entries_merged > 0 && report.main_entries_merged > 0);

        // The merged node opens as a node does, its archive attached.
        let archive = Arc::new(
            RocksDbArchiveStore::open_existing(&merged_dirs.archive)
                .expect("open the merged archive"),
        );
        // Merged in the eras' layout.
        assert_eq!(archive.schema(), schema);
        assert_eq!(
            archive.oldest_archived_block().expect("read bounds"),
            Some(0)
        );
        assert_eq!(
            archive.highest_archived_block().expect("read bounds"),
            Some(HEAD)
        );
        let config = StoreConfig {
            archive: Some(archive.clone()),
            ..StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
        };
        let merged = Store::new_with_config(&merged_dirs.db, EngineType::RocksDB, config)
            .expect("open the merged store");
        merged.load_initial_state().await.expect("load the head");
        assert_eq!(
            merged.get_latest_block_number().expect("read the head"),
            HEAD
        );

        // Every block's state, the seams included.
        assert_serves_as_reference(&merged, &reference, &headers, 0..=HEAD, &tracked);
        let read_back = merged
            .state_view_at(HEAD, headers[HEAD as usize].state_root)
            .expect("open state")
            .expect("head state served")
            .storage_at(BLOCKHASH_CONTRACT, H256::zero())
            .expect("read slot");
        assert_eq!(
            read_back,
            Some(U256::from_big_endian(
                headers[READ_BACK as usize].hash().as_bytes()
            ))
        );

        let slot_keys: Vec<H256> = tracked.slots.iter().map(|(_, slot)| *slot).collect();
        for number in 0..=HEAD {
            let header = &headers[number as usize];
            let hash = header.hash();

            // The block itself.
            assert_eq!(
                merged.get_block_header(number).expect("read header"),
                Some(header.clone()),
                "header of block {number}"
            );
            assert_eq!(
                merged.get_block_body(number).await.expect("read body"),
                reference.get_block_body(number).await.expect("read body"),
                "body of block {number}"
            );
            assert_eq!(
                merged
                    .get_receipts_for_block(&hash)
                    .await
                    .expect("read receipts"),
                reference
                    .get_receipts_for_block(&hash)
                    .await
                    .expect("read receipts"),
                "receipts of block {number}"
            );

            // Its proofs, at checkpoints and between them alike.
            for address in &tracked.accounts {
                let prove = |store: &Store, which: &'static str| {
                    let slot_keys = &slot_keys;
                    let store = store.clone();
                    let address = *address;
                    let state_root = header.state_root;
                    async move {
                        store
                            .get_account_proof_at(number, state_root, address, slot_keys)
                            .await
                            .unwrap_or_else(|error| {
                                panic!(
                                    "prove {address:?} at block {number} ({mode:?}, {which}): \
                                     {error}"
                                )
                            })
                            .map(proof_parts)
                    }
                };
                assert_eq!(
                    prove(&merged, "merged").await,
                    prove(&reference, "reference").await,
                    "proof of {address:?} at block {number}"
                );
                assert!(prove(&merged, "merged").await.is_some());
            }
        }
        merged.shutdown().await.expect("shut the merged store down");
    }
}

/// Eras that do not meet SHALL not merge: a gap between two of them, a state that is not
/// the one the era before ended at, or a first era that does not start at genesis.
#[test]
fn era_seams_are_checked() {
    let root = |byte: u8| H256::repeat_byte(byte);
    let era = |start_block: u64, end_block: u64, start: u8, end: u8| EraDoneManifest {
        start_block,
        end_block,
        start_state_root: root(start),
        end_state_root: root(end),
        end_block_hash: root(end.wrapping_add(0x80)),
        archive_mode: 2,
        trie_checkpoint_stride: 4,
    };
    let meeting = [era(0, 8, 0, 1), era(8, 16, 1, 2), era(16, 24, 2, 3)];
    assert!(check_era_seams(&meeting).is_ok());

    let gap = [era(0, 8, 0, 1), era(12, 16, 1, 2)];
    assert!(check_era_seams(&gap).is_err(), "a gap between eras");

    let other_state = [era(0, 8, 0, 1), era(8, 16, 9, 2)];
    assert!(
        check_era_seams(&other_state).is_err(),
        "an era from another state"
    );

    let not_genesis = [era(4, 8, 0, 1), era(8, 16, 1, 2)];
    assert!(
        check_era_seams(&not_genesis).is_err(),
        "a first era after genesis"
    );

    let off_checkpoint = [era(0, 6, 0, 1), era(6, 16, 1, 2)];
    assert!(
        check_era_seams(&off_checkpoint).is_err(),
        "a sparse era ending between trie checkpoints"
    );
}

fn open_store(path: &std::path::Path) -> Result<Store, ethrex_storage::error::StoreError> {
    Store::new_with_config(path, EngineType::RocksDB, common::without_archive())
}
