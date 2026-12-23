#![cfg(feature = "rocksdb")]
#![forbid(unsafe_code)]

//! End-to-end integration tests for `HistoryFileV1` + `HistorySegmentRouter` +
//! `CompactTxLocatorV2` mounted into `ethrex_storage::Store`, including RocksDB restart
//! auto-discovery, full 32-byte collision verification, BAL fallback, explicit persisted floors,
//! and O(1) `unlink()` pruning (`ethrex#6673` parity).

use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockBody, BlockHeader, LegacyTransaction, Log, Receipt, Transaction, TxKind,
        TxType, block_access_list::BlockAccessList,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    EngineType, Store,
    history_file::{HistoryComponent, HistoryFileWriter},
    history_router::{
        HISTORY_GENERATION_SCHEMA_VERSION, HistoryGenerationManifest, HistoryPruneReport,
        MountedHistorySegmentDescriptor, objects_dir, publish_history_generation,
    },
    packed_history::encode_block_receipts,
    tx_locator_v2::CompactTxLocatorV2Builder,
};

fn make_tx(nonce: u64, to_byte: u8) -> Transaction {
    Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(1_000_000_000u64),
        gas: 21_000,
        to: TxKind::Call(Address::repeat_byte(to_byte)),
        value: U256::from(nonce + 1),
        v: U256::from(27u64),
        r: U256::from(1u64),
        s: U256::from(1u64),
        ..Default::default()
    })
}

fn make_receipt(cum_gas: u64, log_byte: u8) -> Receipt {
    Receipt {
        tx_type: TxType::Legacy,
        succeeded: true,
        post_state_root: None,
        cumulative_gas_used: cum_gas,
        logs: vec![Log {
            address: Address::repeat_byte(log_byte),
            topics: vec![H256::repeat_byte(log_byte)],
            data: vec![log_byte; 8].into(),
        }],
        payer: None,
        frame_receipts: None,
    }
}

#[tokio::test]
async fn mounted_history_serves_bodies_receipts_txs_bals_and_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_dir = dir.path();

    // 1. Create a RocksDB Store with canonical headers 0..=9 (genesis stored whole; blocks 1..=9
    //    have ONLY headers + canonical hashes in RocksDB, NO bodies/receipts/tx_locations in RocksDB!).
    let mut headers = Vec::new();
    let mut bodies = Vec::new();
    let mut receipts_per_block = Vec::new();
    let mut bals_per_block = Vec::new();
    let mut tx_hashes_per_block = Vec::new();

    let mut parent_hash = H256::zero();
    for n in 0..=9u64 {
        let txs = if n == 0 {
            vec![]
        } else {
            vec![
                make_tx(n * 10, (n as u8) + 1),
                make_tx(n * 10 + 1, (n as u8) + 2),
            ]
        };
        let rcpts = if n == 0 {
            vec![]
        } else {
            vec![
                make_receipt(21_000, (n as u8) + 1),
                make_receipt(42_000, (n as u8) + 2),
            ]
        };
        let body = BlockBody {
            transactions: txs.clone(),
            ommers: vec![],
            withdrawals: None,
        };
        let header = BlockHeader {
            number: n,
            parent_hash,
            ..Default::default()
        };
        let hash = header.hash();
        parent_hash = hash;
        let tx_hashes: Vec<H256> = txs.iter().map(|t| t.hash(&NativeCrypto)).collect();
        headers.push(header);
        bodies.push(body);
        receipts_per_block.push(rcpts);
        bals_per_block.push(BlockAccessList::default());
        tx_hashes_per_block.push(tx_hashes);
    }

    let genesis_hash = headers[0].hash();
    {
        let store = Store::new(db_dir, EngineType::RocksDB).expect("open rocksdb");
        store
            .add_block(Block::new(headers[0].clone(), bodies[0].clone()))
            .await
            .expect("add genesis");
        for header in &headers[1..=9] {
            store
                .add_block_header(header.hash(), header.clone())
                .await
                .expect("add header");
            store
                .add_block_number(header.hash(), header.number)
                .await
                .expect("add block number");
        }
        let canon_chain: Vec<(u64, H256)> = (1..=9usize)
            .map(|n| (n as u64, headers[n].hash()))
            .collect();
        store
            .forkchoice_update(canon_chain, 9, headers[9].hash(), None, None)
            .await
            .expect("fcu");

        // Before mounting immutable history, blocks 1..=9 have NO body/receipts/tx locations!
        assert!(store.get_block_body(5).await.expect("body5").is_none());
        assert!(store.get_receipt(5, 0).await.expect("rcpt5").is_none());
        assert!(
            store
                .get_transaction_by_hash(tx_hashes_per_block[5][1])
                .await
                .expect("tx5")
                .is_none()
        );

        // 2. Write two disjoint immutable HistoryFileV1 segments: seg1 (1..=5) and seg2 (6..=9)
        //    plus CompactTxLocatorV2 for 1..=9 and publish generation 1 atomically.
        let objs = objects_dir(db_dir);
        std::fs::create_dir_all(&objs).expect("mkdir objs");

        let build_seg = |id: &str, first: usize, last: usize| -> MountedHistorySegmentDescriptor {
            let b_name = format!("{id}.bodies");
            let r_name = format!("{id}.receipts");
            let bal_name = format!("{id}.bals");
            let mut bw = HistoryFileWriter::create(
                &objs.join(&b_name),
                HistoryComponent::Bodies,
                1,
                genesis_hash,
                4,
                3,
            )
            .expect("bw");
            let mut rw = HistoryFileWriter::create(
                &objs.join(&r_name),
                HistoryComponent::Receipts,
                1,
                genesis_hash,
                4,
                3,
            )
            .expect("rw");
            let mut balw = HistoryFileWriter::create(
                &objs.join(&bal_name),
                HistoryComponent::BlockAccessLists,
                1,
                genesis_hash,
                4,
                3,
            )
            .expect("balw");
            for blk in first..=last {
                let h = headers[blk].hash();
                bw.push_block(blk as u64, h, bodies[blk].encode_to_vec())
                    .expect("push b");
                let r_bytes = encode_block_receipts(&receipts_per_block[blk])
                    .expect("enc r")
                    .unwrap_or_default();
                rw.push_block(blk as u64, h, r_bytes).expect("push r");
                balw.push_block(blk as u64, h, bals_per_block[blk].encode_to_vec())
                    .expect("push bal");
            }
            let bs = bw.finish().expect("fin b");
            let rs = rw.finish().expect("fin r");
            let bals = balw.finish().expect("fin bal");
            MountedHistorySegmentDescriptor {
                id: id.to_string(),
                first_block: first as u64,
                last_block: last as u64,
                parent_hash: headers[first - 1].hash(),
                first_hash: headers[first].hash(),
                last_hash: headers[last].hash(),
                bodies_object: b_name,
                bodies_sha256: hex::encode(bs.file_sha256),
                receipts_object: r_name,
                receipts_sha256: hex::encode(rs.file_sha256),
                bals_object: Some(bal_name),
                bals_sha256: Some(hex::encode(bals.file_sha256)),
            }
        };

        let seg1 = build_seg("seg-1-5", 1, 5);
        let seg2 = build_seg("seg-6-9", 6, 9);

        let gen1_dir = ethrex_storage::history_router::generation_dir(db_dir, 1);
        let locator_dir = gen1_dir.join("locator");
        let spill_dir = dir.path().join("locator_spill");
        let mut lb = CompactTxLocatorV2Builder::new(&spill_dir).expect("lb");
        for (blk, tx_hashes) in (1u64..).zip(&tx_hashes_per_block[1..=9]) {
            lb.push_block(blk, tx_hashes).expect("push tx");
        }
        lb.finish(&locator_dir).expect("finish locator");

        let manifest = HistoryGenerationManifest {
            schema_version: HISTORY_GENERATION_SCHEMA_VERSION,
            generation: 1,
            chain_id: 1,
            genesis_hash,
            first_block: 1,
            last_block: 9,
            body_floor: 1,
            receipt_floor: 1,
            tx_index_floor: Some(1),
            verified_through: 9,
            genesis_segment: None,
            segments: vec![seg1, seg2],
            locator_dir: Some("locator".to_string()),
        };
        let router = publish_history_generation(db_dir, &manifest, true).expect("publish gen 1");
        store.set_mounted_history(Some(router)).expect("mount live");
        store
            .publish_mounted_history_bounds(1, 1, Some(1), 9, 1)
            .await
            .expect("publish bounds");

        // Verify live Store serves bodies, receipts, tx locations, tx indexing, and BALs!
        for blk in 1..=9usize {
            let body = store
                .get_block_body(blk as u64)
                .await
                .expect("get body")
                .expect("body present");
            assert_eq!(body.transactions.len(), 2);
            let rcpts = store
                .get_receipts_for_block(&headers[blk].hash())
                .await
                .expect("get rcpts");
            assert_eq!(rcpts.len(), 2);
            assert_eq!(rcpts[1].cumulative_gas_used, 42_000);
            for (idx, &tx_hash) in tx_hashes_per_block[blk].iter().enumerate() {
                let loc = store
                    .get_transaction_location(tx_hash)
                    .await
                    .expect("get loc")
                    .expect("loc present");
                assert_eq!(loc, (blk as u64, headers[blk].hash(), idx as u64));
                assert!(
                    store
                        .is_transaction_indexed_in(tx_hash, headers[blk].hash())
                        .await
                        .expect("indexed")
                );
            }
            assert!(
                store
                    .get_block_access_list(headers[blk].hash())
                    .expect("get bal")
                    .is_some()
            );
        }
    }

    // 3. Reopen RocksDB Store fresh from disk: MUST auto-discover and auto-mount generation 1!
    {
        let reopened = Store::new(db_dir, EngineType::RocksDB).expect("reopen rocksdb");
        let cov = reopened
            .mounted_history()
            .expect("auto-mounted on startup")
            .coverage();
        assert_eq!(cov.generation, 1);
        assert_eq!(cov.first_block, 1);
        assert_eq!(cov.last_block, 9);
        assert!(cov.has_bals);
        assert_eq!(reopened.get_body_floor().await.expect("bf"), Some(1));
        assert_eq!(reopened.get_receipt_floor().await.expect("rf"), Some(1));
        assert_eq!(
            reopened.get_verified_history_through().await.expect("vt"),
            Some(9)
        );
        assert_eq!(
            reopened.get_active_history_generation().await.expect("ag"),
            Some(1)
        );
        // Spot-check tx lookup & receipt read after restart!
        let loc = reopened
            .get_transaction_location(tx_hashes_per_block[7][1])
            .await
            .expect("loc after restart")
            .expect("present");
        assert_eq!(loc, (7, headers[7].hash(), 1));

        // Verify sequential canonical header chain check passes on valid persisted chain
        // and fails closed on mismatched genesis/tip anchors.
        reopened
            .verify_canonical_header_chain_sequential(genesis_hash, 9, headers[9].hash())
            .expect("valid canonical header chain must pass");
        assert!(
            reopened
                .verify_canonical_header_chain_sequential(
                    H256::from_low_u64_be(999),
                    9,
                    headers[9].hash()
                )
                .is_err()
        );
        assert!(
            reopened
                .verify_canonical_header_chain_sequential(
                    genesis_hash,
                    9,
                    H256::from_low_u64_be(999)
                )
                .is_err()
        );
    }

    // 4. O(1) unlink pruning below barrier 6: removes seg-1-5, retains seg-6-9!
    let floors = async |store: &Store| {
        [
            Some(store.get_earliest_block_number().await.expect("earliest")),
            store.get_body_floor().await.expect("body floor"),
            store.get_receipt_floor().await.expect("receipt floor"),
            store.get_tx_index_floor().await.expect("tx index floor"),
        ]
    };
    {
        let store = Store::new(db_dir, EngineType::RocksDB).expect("open to prune");
        let dry_run = store
            .prune_mounted_history(db_dir, 6, true)
            .await
            .expect("dry run")
            .expect("report");
        assert_eq!(
            floors(&store).await,
            [Some(1); 4],
            "a dry run moved a floor"
        );
        assert!(objects_dir(db_dir).join("seg-1-5.bodies").exists());

        let report = store
            .prune_mounted_history(db_dir, 6, false)
            .await
            .expect("prune")
            .expect("report");
        assert_eq!(report.pruned_segments, vec!["seg-1-5".to_string()]);
        assert_eq!(report.new_generation, Some(2));
        assert_eq!(report.retained_first_block, 6);
        assert_eq!(
            HistoryPruneReport {
                dry_run: false,
                new_generation: Some(2),
                ..dry_run
            },
            report,
            "the dry run announced something else"
        );
        for object in ["bodies", "receipts", "bals"] {
            assert!(
                !objects_dir(db_dir)
                    .join(format!("seg-1-5.{object}"))
                    .exists()
            );
            assert!(
                objects_dir(db_dir)
                    .join(format!("seg-6-9.{object}"))
                    .exists()
            );
        }
        store.shutdown().await.expect("shutdown");
    }

    // 5. After a restart, the retained blocks are served whole, by number and by transaction.
    let store = Store::new(db_dir, EngineType::RocksDB).expect("reopen after pruning");
    let coverage = store.mounted_history().expect("mounted").coverage();
    assert_eq!(coverage.generation, 2);
    assert_eq!((coverage.first_block, coverage.last_block), (6, 9));
    assert_eq!(floors(&store).await, [Some(6); 4]);
    assert_eq!(
        store.get_active_history_generation().await.expect("active"),
        Some(2)
    );
    for blk in 1..=9usize {
        let kept = blk >= 6;
        let hash = headers[blk].hash();
        let body = store.get_block_body(blk as u64).await.expect("get body");
        assert_eq!(body.is_some(), kept, "body of block {blk}");
        for (idx, &tx_hash) in tx_hashes_per_block[blk].iter().enumerate() {
            assert_eq!(
                store
                    .get_transaction_location(tx_hash)
                    .await
                    .expect("get location"),
                kept.then_some((blk as u64, hash, idx as u64)),
                "transaction {idx} of block {blk}"
            );
            assert_eq!(
                store
                    .is_transaction_indexed_in(tx_hash, hash)
                    .await
                    .expect("indexed"),
                kept
            );
        }
        if kept {
            let receipts = store.get_receipts_for_block(&hash).await.expect("receipts");
            assert_eq!(receipts.len(), 2, "receipts of block {blk}");
        }
    }

    // 6. Filling the blocks below back in lowers the floors with the frontier.
    store
        .publish_backfill_history_bounds(4, 5)
        .await
        .expect("backfill join");
    assert_eq!(floors(&store).await, [Some(4), Some(4), Some(4), Some(5)]);
    store.update_earliest_block_number(2).await.expect("update");
    assert_eq!(floors(&store).await, [Some(2), Some(2), Some(2), Some(5)]);
}
