use anyhow::Result;
use ethrex_common::{
    Address, H256, Signature, U256,
    types::{
        AccountUpdate, BYTES_PER_BLOB, BlobsBundle, Fork, balance_diff::BalanceDiff, batch::Batch,
        fee_config::FeeConfig,
    },
};
use ethrex_l2_common::prover::{ProofBytes, ProverInputData, ProverOutput, ProverType};
use ethrex_storage_rollup::{EngineTypeRollup, RollupStoreError, SQLStore, StoreRollup};
use futures::executor::block_on;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[tokio::test]
async fn test_schema_tables() -> Result<()> {
    let store = SQLStore::new(":memory:")?;
    let tables = [
        "blocks",
        "l1_messages",
        "privileged_transactions",
        "state_roots",
        "last_block_hashes",
        "seal_generations",
        "blob_bundles",
        "account_updates",
        "operation_count",
        "latest_sent",
        "batch_proofs",
        "block_signatures",
        "batch_signatures",
        "batch_prover_input",
        "execute_inputs",
    ];
    let mut attributes = Vec::new();
    for table in tables {
        let mut rows = store
            .query(format!("PRAGMA table_info({table})").as_str(), ())
            .await?;
        while let Some(row) = rows.next().await? {
            // (table, name, type)
            attributes.push((
                table.to_string(),
                row.get_str(1)?.to_string(),
                row.get_str(2)?.to_string(),
            ))
        }
    }
    for (table, name, given_type) in attributes {
        let expected_type = match (table.as_str(), name.as_str()) {
            ("blocks", "block_number") => "INT",
            ("blocks", "batch") => "INT",
            ("l1_messages", "batch") => "INT",
            ("l1_messages", "idx") => "INT",
            ("l1_messages", "message_hash") => "BLOB",
            ("privileged_transactions", "batch") => "INT",
            ("privileged_transactions", "transactions_hash") => "BLOB",
            ("state_roots", "batch") => "INT",
            ("state_roots", "state_root") => "BLOB",
            ("last_block_hashes", "batch") => "INT",
            ("last_block_hashes", "last_block_hash") => "BLOB",
            ("seal_generations", "batch") => "INT",
            ("seal_generations", "generation") => "INT",
            ("blob_bundles", "batch") => "INT",
            ("blob_bundles", "idx") => "INT",
            ("blob_bundles", "blob_bundle") => "BLOB",
            ("account_updates", "block_number") => "INT",
            ("account_updates", "updates") => "BLOB",
            ("operation_count", "_id") => "INT",
            ("operation_count", "transactions") => "INT",
            ("operation_count", "privileged_transactions") => "INT",
            ("operation_count", "messages") => "INT",
            ("latest_sent", "_id") => "INT",
            ("latest_sent", "batch") => "INT",
            ("batch_proofs", "batch") => "INT",
            ("batch_proofs", "prover_type") => "INT",
            ("batch_proofs", "proof") => "BLOB",
            ("block_signatures", "block_hash") => "BLOB",
            ("block_signatures", "signature") => "BLOB",
            ("batch_signatures", "batch") => "INT",
            ("batch_signatures", "signature") => "BLOB",
            ("batch_prover_input", "batch") => "INT",
            ("batch_prover_input", "prover_version") => "TEXT",
            ("batch_prover_input", "prover_input") => "BLOB",
            ("execute_inputs", "block_hash") => "BLOB",
            ("execute_inputs", "block_number") => "INT",
            ("execute_inputs", "input") => "BLOB",
            _ => {
                return Err(anyhow::Error::msg(
                    "unexpected attribute {name} in table {table}",
                ));
            }
        };
        assert_eq!(given_type, expected_type);
    }
    Ok(())
}

/// The hashes of a batch are read when the node starts and before every commitment. A row with
/// one of another length has to be an error for the caller to handle.
#[tokio::test]
async fn hashes_with_a_wrong_length_are_errors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    let hash = H256::repeat_byte(0x42);
    let batch = Batch {
        number: 1,
        first_block: 1,
        last_block: 2,
        last_block_hash: Some(hash),
        state_root: hash,
        l1_in_messages_rolling_hash: hash,
        l1_out_message_hashes: vec![hash],
        balance_diffs: vec![BalanceDiff {
            chain_id: U256::one(),
            value: U256::one(),
            value_per_token: Vec::new(),
            message_hashes: vec![hash, hash],
        }],
        commit_tx: Some(hash),
        verify_tx: Some(hash),
        ..Default::default()
    };
    let database = SQLStore::new(&path)?;

    for (table, column) in [
        ("state_roots", "state_root"),
        ("last_block_hashes", "last_block_hash"),
        ("privileged_transactions", "transactions_hash"),
        ("l1_messages", "message_hash"),
        ("balance_diffs", "chain_id"),
        ("balance_diffs", "value"),
        ("balance_diffs", "message_hashes"),
        ("commit_txs", "commit_tx"),
        ("verify_txs", "verify_tx"),
    ] {
        store.revert_to_batch(0).await?;
        database
            .query("DELETE FROM balance_diffs", ())
            .await?
            .next()
            .await?;
        store.seal_batch(batch.clone()).await?;
        let is_ok = async || match (table, column) {
            ("state_roots", _) => store.get_state_root_by_batch(1).await.is_ok(),
            ("last_block_hashes", _) => store.get_last_block_hash_by_batch(1).await.is_ok(),
            ("privileged_transactions", _) => store
                .get_l1_in_messages_rolling_hash_by_batch_number(1)
                .await
                .is_ok(),
            ("l1_messages", _) => store.get_l1_out_message_hashes_by_batch(1).await.is_ok(),
            ("balance_diffs", _) => store.get_balance_diffs_by_batch(1).await.is_ok(),
            ("commit_txs", _) => store.get_commit_tx_by_batch(1).await.is_ok(),
            _ => store.get_verify_tx_by_batch(1).await.is_ok(),
        };
        assert!(is_ok().await, "{table}.{column}");

        for length in [31, 33] {
            database
                .query(
                    format!("UPDATE {table} SET {column} = ?1 WHERE batch = 1").as_str(),
                    vec![vec![0x42_u8; length]],
                )
                .await?
                .next()
                .await?;
            assert!(!is_ok().await, "{table}.{column} with {length} bytes");
        }
    }
    Ok(())
}

/// It is the only record of which blocks a batch has, so it must never be another batch's.
#[tokio::test]
async fn the_last_block_hash_of_a_batch_is_the_one_it_was_sealed_with() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let batch = |number: u64, last_block_hash| Batch {
        number,
        first_block: number,
        last_block: number,
        last_block_hash,
        ..Default::default()
    };
    let hash = |store: StoreRollup, number| async move {
        let hash = store.get_last_block_hash_by_batch(number).await?;
        let batch = store.get_batch(number, Fork::Osaka).await?;
        assert_eq!(batch.and_then(|batch| batch.last_block_hash), hash);
        anyhow::Ok(hash)
    };
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        assert_eq!(hash(store.clone(), 0).await?, None);
        assert_eq!(hash(store.clone(), 1).await?, None);

        let [first, second] = [1, 2].map(|byte| Some(H256::repeat_byte(byte)));
        store.seal_batch(batch(1, first)).await?;
        store.seal_batch(batch(2, second)).await?;
        assert_eq!(hash(store.clone(), 1).await?, first);
        assert_eq!(hash(store.clone(), 2).await?, second);

        store.revert_to_batch(1).await?;
        assert_eq!(hash(store.clone(), 1).await?, first);
        assert_eq!(hash(store.clone(), 2).await?, None);

        store.seal_batch(batch(1, None)).await?;
        assert_eq!(hash(store.clone(), 1).await?, None);
    }
    Ok(())
}

/// The account updates are stored by the number of the block, and once a batch is reverted other
/// blocks can take the numbers of its ones.
#[tokio::test]
async fn reverting_batches_removes_the_account_updates_after_the_last_one_kept() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        // The numbers of the blocks that keep their updates after reverting to a batch.
        for (last_kept_batch, kept) in [
            (0, 0..=0),
            (1, 0..=2),
            (2, 0..=5),
            (3, 0..=5),
            (u64::MAX, 0..=5),
        ] {
            let path = dir.path().join(format!("{engine:?}_{last_kept_batch}"));
            let store = StoreRollup::new(&path, engine)?;
            store.init().await?;
            let updates = |block: u64| vec![AccountUpdate::new(Address::from_low_u64_be(block))];
            // Blocks 6 and 7 aren't in any batch yet.
            for block in 0..=7 {
                store
                    .store_account_updates_by_block_number(block, updates(block))
                    .await?;
            }
            store.seal_batch(peers_batch(1, 1, 2)).await?;
            store.seal_batch(peers_batch(2, 3, 5)).await?;
            for block in 0..=7 {
                let stored = store.get_account_updates_by_block_number(block).await?;
                assert_eq!(stored, Some(updates(block)), "sealing keeps them");
            }

            store.revert_to_batch(last_kept_batch).await?;

            for block in 0..=7 {
                let stored = store.get_account_updates_by_block_number(block).await?;
                let expected = kept.contains(&block).then(|| updates(block));
                assert_eq!(stored, expected, "{engine:?}, {last_kept_batch}, {block}");
            }
        }

        // Without any batch there is no block to keep the updates of, except for the genesis one.
        let store = StoreRollup::new(&dir.path().join(format!("{engine:?}")), engine)?;
        for block in [0, 1] {
            store
                .store_account_updates_by_block_number(block, Vec::new())
                .await?;
        }
        store.revert_to_batch(0).await?;
        for (block, expected) in [(0, Some(Vec::new())), (1, None)] {
            let stored = store.get_account_updates_by_block_number(block).await?;
            assert_eq!(stored, expected);
        }
        store.delete_account_updates_by_block_number(0).await?;
        assert_eq!(store.get_account_updates_by_block_number(0).await?, None);
    }
    Ok(())
}

fn prover_input(elasticity_multiplier: u64) -> ProverInputData {
    ProverInputData {
        blocks: Vec::new(),
        execution_witness: Default::default(),
        elasticity_multiplier,
        blob_commitment: [0; 48],
        blob_proof: [0; 48],
        fee_configs: Vec::new(),
    }
}

/// Peers don't send the hash of the last block.
fn peers_batch(number: u64, first_block: u64, last_block: u64) -> Batch {
    Batch {
        number,
        first_block,
        last_block,
        state_root: H256::repeat_byte(0xaa),
        ..Default::default()
    }
}

/// A batch of this node with number 1, and what the hash of its last block is.
fn own_batch() -> (Batch, Option<H256>) {
    let last_block_hash = Some(H256::repeat_byte(0xbb));
    let batch = Batch {
        last_block_hash,
        ..peers_batch(1, 1, 3)
    };
    (batch, last_block_hash)
}

const PEERS_SIGNATURE: Signature = Signature::repeat_byte(0xcc);

async fn seal_from_peer(store: &StoreRollup, batch: Batch) -> Result<bool> {
    Ok(store.seal_next_batch(batch, PEERS_SIGNATURE).await?)
}

/// Which prover input is stored for a batch and a version.
async fn stored_input(store: &StoreRollup, batch: u64, version: &str) -> Result<Option<u64>> {
    let input = store.get_prover_input_by_batch_and_version(batch, version);
    Ok(input.await?.map(|input| input.elasticity_multiplier))
}

/// The committer can seal a batch while a peer's with the same number is on its way.
#[tokio::test]
async fn a_batch_from_a_peer_does_not_replace_the_one_sealed_here() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        let (ours, last_block_hash) = own_batch();
        store
            .seal_batch_with_prover_input(ours, "ours", prover_input(1))
            .await?;

        // The last one starts at a block of batch 1.
        for theirs in [
            peers_batch(1, 1, 3),
            peers_batch(1, 1, 2),
            peers_batch(2, 3, 4),
        ] {
            assert!(!seal_from_peer(&store, theirs).await?);
            assert_eq!(store.get_batch_number().await?, Some(1));
            let stored = store.get_batch(1, Fork::Osaka).await?;
            assert_eq!(
                stored.map(|batch| (batch.last_block, batch.last_block_hash)),
                Some((3, last_block_hash))
            );
            assert_eq!(stored_input(&store, 1, "ours").await?, Some(1));
            for number in [1, 2] {
                assert_eq!(store.get_signature_by_batch(number).await?, None);
            }
        }

        assert!(seal_from_peer(&store, peers_batch(2, 4, 4)).await?);
        assert_eq!(stored_input(&store, 1, "ours").await?, Some(1));
        let signature = store.get_signature_by_batch(2).await?;
        assert_eq!(signature, Some(PEERS_SIGNATURE));
    }
    Ok(())
}

#[tokio::test]
async fn a_batch_from_a_peer_without_blocks_is_not_sealed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        assert!(seal_from_peer(&store, peers_batch(1, 1, 4)).await?);

        for last_block in [0, 3, 4] {
            assert!(!seal_from_peer(&store, peers_batch(2, 5, last_block)).await?);
            assert_eq!(store.get_batch_number().await?, Some(1));
            assert_eq!(store.get_state_root_by_batch(2).await?, None);
            assert_eq!(store.get_signature_by_batch(2).await?, None);
            let blocks = store.get_block_numbers_by_batch(1).await?;
            assert_eq!(blocks, Some(vec![1, 2, 3, 4]));
        }

        assert!(seal_from_peer(&store, peers_batch(2, 5, 5)).await?);
    }
    Ok(())
}

/// The committer seals its batch even if a peer's was sealed while it was preparing it.
#[tokio::test]
async fn a_batch_of_this_node_does_not_keep_the_blocks_of_the_one_it_replaces() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        assert!(seal_from_peer(&store, peers_batch(1, 1, 5)).await?);

        let (ours, last_block_hash) = own_batch();
        store
            .seal_batch_with_prover_input(ours, "ours", prover_input(1))
            .await?;

        let stored = store.get_batch(1, Fork::Osaka).await?;
        assert_eq!(
            stored.map(|batch| (batch.last_block, batch.last_block_hash)),
            Some((3, last_block_hash))
        );
        for (block, batch) in [(0, Some(0)), (1, Some(1)), (3, Some(1)), (4, None)] {
            assert_eq!(store.get_batch_number_by_block(block).await?, batch);
        }
        assert_eq!(store.get_signature_by_batch(1).await?, None);
        assert!(seal_from_peer(&store, peers_batch(2, 4, 5)).await?);
    }
    Ok(())
}

/// A proof that tells which one it is.
fn proof(byte: u8) -> ProverOutput {
    ProverOutput::Proof(ProofBytes {
        prover_type: ProverType::Exec,
        proof: vec![byte],
    })
}

async fn stored_proof(store: &StoreRollup, batch: u64) -> Result<Option<u8>> {
    let proof = store.get_proof_by_batch_and_type(batch, ProverType::Exec);
    Ok(proof.await?.map(|proof| match proof {
        ProverOutput::Proof(proof) => proof.proof[0],
        _ => panic!("another kind of proof"),
    }))
}

/// What is stored for a batch, whatever it is, as text.
async fn stored(store: &StoreRollup, batch: u64) -> Result<Vec<(&'static str, String)>> {
    let proof = store.get_proof_by_batch_and_type(batch, ProverType::Exec);
    let stored = [
        (
            "blocks",
            format!("{:?}", store.get_block_numbers_by_batch(batch).await?),
        ),
        (
            "messages",
            format!(
                "{:?}",
                store.get_l1_out_message_hashes_by_batch(batch).await?
            ),
        ),
        (
            "balance diffs",
            format!("{:?}", store.get_balance_diffs_by_batch(batch).await?),
        ),
        (
            "L1 messages",
            format!(
                "{:?}",
                store
                    .get_l1_in_messages_rolling_hash_by_batch_number(batch)
                    .await?
            ),
        ),
        (
            "L2 messages",
            format!(
                "{:?}",
                store
                    .get_l2_in_message_rolling_hashes_by_batch(batch)
                    .await?
            ),
        ),
        (
            "state root",
            format!("{:?}", store.get_state_root_by_batch(batch).await?),
        ),
        (
            "last block hash",
            format!("{:?}", store.get_last_block_hash_by_batch(batch).await?),
        ),
        (
            "blobs",
            format!(
                "{:?}",
                store
                    .get_blobs_by_batch(batch)
                    .await?
                    .map(|blobs| blobs.len())
            ),
        ),
        (
            "commit",
            format!("{:?}", store.get_commit_tx_by_batch(batch).await?),
        ),
        (
            "verify",
            format!("{:?}", store.get_verify_tx_by_batch(batch).await?),
        ),
        (
            "signature",
            format!("{:?}", store.get_signature_by_batch(batch).await?),
        ),
        ("proof", format!("{:?}", proof.await?.map(|_| ()))),
        (
            "prover input",
            format!("{:?}", stored_input(store, batch, "ours").await?),
        ),
    ];
    Ok(stored.into())
}

/// Seals a batch of a peer with these blocks, and stores everything there can be for it.
async fn seal_complete_batch(store: &StoreRollup, batch: Batch) -> Result<()> {
    let number = batch.number;
    let hash = H256::repeat_byte(1);
    let batch = Batch {
        last_block_hash: Some(hash),
        l1_out_message_hashes: vec![hash],
        l2_in_message_rolling_hashes: vec![(1, hash)],
        balance_diffs: vec![BalanceDiff {
            chain_id: U256::one(),
            value: U256::one(),
            value_per_token: Vec::new(),
            message_hashes: vec![hash],
        }],
        blobs_bundle: BlobsBundle {
            blobs: vec![[0; BYTES_PER_BLOB]],
            ..Default::default()
        },
        commit_tx: Some(hash),
        verify_tx: Some(hash),
        ..batch
    };
    assert!(seal_from_peer(store, batch).await?);
    store
        .store_prover_input_by_batch_and_version(number, "ours", prover_input(1))
        .await?;
    let generation = store.get_seal_generation(number).await?;
    let generation = generation.expect("it is sealed");
    assert!(
        store
            .store_proof_by_batch_and_type(number, generation, ProverType::Exec, proof(1))
            .await?
    );
    Ok(())
}

/// The tables of a database that have a batch in each row, without the only one whose rows stay when
/// the batches are removed.
async fn tables_with_batches(database: &SQLStore) -> Result<Vec<String>> {
    let mut rows = database
        .query(
            "SELECT tables.name FROM sqlite_master tables
             JOIN pragma_table_info(tables.name) columns ON columns.name = 'batch'
             WHERE tables.type = 'table' AND tables.name != 'seal_generations'",
            (),
        )
        .await?;
    let mut tables = Vec::new();
    while let Some(row) = rows.next().await? {
        tables.push(row.get_str(0)?.to_owned());
    }
    Ok(tables)
}

/// The tables of the database at `path` with any row of the batches after this one.
async fn tables_with_later_batches(path: &Path, batch: u64) -> Result<Vec<String>> {
    let database = SQLStore::new(path)?;
    let mut found = Vec::new();
    for table in tables_with_batches(&database).await? {
        let query = format!("SELECT * FROM {table} WHERE batch > ?1");
        let mut rows = database.query(&query, vec![batch]).await?;
        if rows.next().await?.is_some() {
            found.push(table);
        }
    }
    Ok(found)
}

/// A peer's batches can be sealed while the committer prepares the first of them. The others go on
/// from its last block, so they would never follow one that ends at another. What was stored for the
/// first one isn't of the new one either: with its proof there, nobody would prove the new one.
#[tokio::test]
async fn nothing_is_left_of_a_replaced_batch_and_the_ones_after_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        for with_input in [false, true] {
            let path = dir.path().join(format!("replaced_{with_input}"));
            let store = StoreRollup::new(&path, engine)?;
            store.init().await?;
            let nothing = [stored(&store, 1).await?, stored(&store, 2).await?];
            seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
            let first = stored(&store, 1).await?;
            seal_complete_batch(&store, peers_batch(2, 4, 5)).await?;
            // Every kind of data is there to be removed.
            for (number, nothing) in [(1, &nothing[0]), (2, &nothing[1])] {
                for (before, after) in nothing.iter().zip(stored(&store, number).await?) {
                    assert_ne!(*before, after);
                }
            }
            assert_eq!(stored(&store, 1).await?, first);
            if engine == EngineTypeRollup::SQL {
                assert!(!tables_with_later_batches(&path, 1).await?.is_empty());
            }

            // The same batch in a store where it doesn't replace any.
            let new_store = StoreRollup::new(&path.with_extension("new"), engine)?;
            new_store.init().await?;
            for store in [&store, &new_store] {
                let (ours, _) = own_batch();
                let ours = Batch {
                    last_block: 2,
                    ..ours
                };
                if with_input {
                    let input = prover_input(2);
                    store
                        .seal_batch_with_prover_input(ours, "new", input)
                        .await?;
                } else {
                    store.seal_batch(ours).await?;
                }
            }

            assert_eq!(store.get_batch_number().await?, Some(1));
            assert_eq!(stored(&store, 1).await?, stored(&new_store, 1).await?);
            assert_eq!(stored(&store, 2).await?, nothing[1]);
            for number in [1, 2] {
                let proof = store.get_proof_by_batch_and_type(number, ProverType::Exec);
                assert!(proof.await?.is_none());
                assert_eq!(store.get_commit_tx_by_batch(number).await?, None);
                assert_eq!(store.get_verify_tx_by_batch(number).await?, None);
                assert_eq!(store.get_signature_by_batch(number).await?, None);
                assert_eq!(stored_input(&store, number, "ours").await?, None);
            }
            let input = with_input.then_some(2);
            assert_eq!(stored_input(&store, 1, "new").await?, input);
            let blocks = store.get_block_numbers_by_batch(1).await?;
            assert_eq!(blocks, Some(vec![1, 2]));
            for (block, batch) in [(2, Some(1)), (3, None), (4, None), (5, None)] {
                assert_eq!(store.get_batch_number_by_block(block).await?, batch);
            }
            assert!(!store.contains_batch(&2).await?);
            if engine == EngineTypeRollup::SQL {
                let tables = tables_with_later_batches(&path, 1).await?;
                assert_eq!(tables, Vec::<String>::new());
            }
            assert!(seal_from_peer(&store, peers_batch(2, 3, 5)).await?);
        }
    }
    Ok(())
}

#[tokio::test]
async fn the_batches_after_a_replaced_one_stay_if_the_new_one_is_not_sealed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
    seal_complete_batch(&store, peers_batch(2, 4, 5)).await?;
    let before = [stored(&store, 1).await?, stored(&store, 2).await?];
    // It is the last thing to be written.
    SQLStore::new(&path)?
        .query(
            "CREATE TRIGGER fails BEFORE INSERT ON batch_prover_input
             BEGIN SELECT RAISE(ABORT, 'fails'); END",
            (),
        )
        .await?
        .next()
        .await?;

    let (ours, _) = own_batch();
    let sealed = store.seal_batch_with_prover_input(ours, "ours", prover_input(2));
    assert!(sealed.await.is_err());

    let after = [stored(&store, 1).await?, stored(&store, 2).await?];
    assert_eq!(after, before);
    Ok(())
}

/// Which batches come after the new one is known once nobody else can seal any.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_sealed_by_another_process_meanwhile_is_removed_too() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for with_input in [false, true] {
        let path = dir.path().join(format!("rollup_store_{with_input}"));
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
        store.init().await?;
        assert!(seal_from_peer(&store, peers_batch(1, 1, 3)).await?);
        let other = SQLStore::new(&path)?;
        other.query("BEGIN IMMEDIATE", ()).await?;

        let sealing = tokio::spawn({
            let store = store.clone();
            async move {
                let (ours, _) = own_batch();
                if with_input {
                    let input = prover_input(1);
                    store
                        .seal_batch_with_prover_input(ours, "ours", input)
                        .await
                } else {
                    store.seal_batch(ours).await
                }
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        for statement in [
            "INSERT INTO blocks VALUES (4, 2)",
            "INSERT INTO state_roots VALUES (2, zeroblob(32))",
            "COMMIT",
        ] {
            other.query(statement, ()).await?;
        }

        sealing.await??;
        assert_eq!(store.get_batch_number().await?, Some(1));
        assert_eq!(store.get_batch_number_by_block(4).await?, None);
        let (_, last_block_hash) = own_batch();
        let stored = store.get_last_block_hash_by_batch(1).await?;
        assert_eq!(stored, last_block_hash);
    }
    Ok(())
}

/// The first batch is sealed when a store is created, and sealing it again would remove the rest.
#[tokio::test]
async fn starting_again_keeps_every_batch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let mut store = StoreRollup::new(&path, engine)?;
        store.init().await?;
        assert_eq!(store.get_batch_number().await?, Some(0));
        seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
        seal_complete_batch(&store, peers_batch(2, 4, 5)).await?;
        let before = [stored(&store, 1).await?, stored(&store, 2).await?];

        for _ in 0..2 {
            if engine == EngineTypeRollup::SQL {
                store = StoreRollup::new(&path, engine)?;
            }
            store.init().await?;
            assert_eq!(store.get_batch_number().await?, Some(2));
            let after = [stored(&store, 1).await?, stored(&store, 2).await?];
            assert_eq!(after, before);
        }
    }
    Ok(())
}

/// Sealing batch 0 would remove all the others, and a store that has them isn't a new one.
#[tokio::test]
async fn a_store_that_lost_its_first_batch_keeps_the_others() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let hash = H256::repeat_byte(1);
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        for left in ["batches", "commit", "verify", "prover input"] {
            let store = StoreRollup::new(&path.with_extension(left), engine)?;
            match left {
                "batches" => {
                    store.seal_batch(peers_batch(1, 1, 3)).await?;
                    seal_complete_batch(&store, peers_batch(2, 4, 5)).await?;
                }
                "commit" => store.store_commit_tx_by_batch(2, hash).await?,
                "verify" => store.store_verify_tx_by_batch(2, hash).await?,
                _ => {
                    store
                        .store_prover_input_by_batch_and_version(2, "ours", prover_input(1))
                        .await?;
                }
            }
            let before = [stored(&store, 1).await?, stored(&store, 2).await?];

            for _ in 0..2 {
                let started = store.init().await;
                assert!(
                    matches!(started, Err(RollupStoreError::MissingGenesisBatch)),
                    "{left}: {started:?}"
                );
                let after = [stored(&store, 1).await?, stored(&store, 2).await?];
                assert_eq!(after, before, "{left}");
                assert!(!store.contains_batch(&0).await?);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_database_with_a_part_of_a_batch_is_not_taken_for_a_new_one() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let new_database = |name: &str| {
        let path = dir.path().join(name);
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
        anyhow::Ok((store, SQLStore::new(&path)?))
    };
    let run = async |database: &SQLStore, statement: &str| -> Result<()> {
        assert!(database.query(statement, ()).await?.next().await?.is_none());
        Ok(())
    };
    let count = async |database: &SQLStore, table: &str| -> Result<i64> {
        let count = format!("SELECT COUNT(*) FROM {table}");
        let row = database.query(&count, ()).await?.next().await?;
        Ok(row.expect("a count").get::<i64>(0)?)
    };

    let (_, database) = new_database("empty")?;
    let mut tables = tables_with_batches(&database).await?;
    // They have one row each, with the last batch that was verified or sent.
    tables.retain(|table| !table.starts_with("latest_sent"));
    assert_eq!(tables.len(), 14);
    for table in &tables {
        let (store, database) = new_database(table)?;
        run(
            &database,
            &format!("INSERT INTO {table} (batch) VALUES (5)"),
        )
        .await?;

        let started = store.init().await;

        assert!(
            matches!(started, Err(RollupStoreError::MissingGenesisBatch)),
            "{table}: {started:?}"
        );
        assert_eq!(count(&database, table).await?, 1, "{table}");
        assert!(!store.contains_batch(&0).await?, "{table}");
        run(&database, &format!("DELETE FROM {table}")).await?;
        store.init().await?;
        assert!(store.contains_batch(&0).await?, "{table}");
    }

    // The first batch itself can have lost something too. The node only starts if it can be read.
    let mut needed = Vec::new();
    for table in &tables {
        let (store, database) = new_database(&format!("first_{table}"))?;
        store.init().await?;
        seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
        let before = [stored(&store, 0).await?, stored(&store, 1).await?];
        run(&database, &format!("DELETE FROM {table} WHERE batch = 0")).await?;
        let left = stored(&store, 0).await?;
        let is_readable = matches!(store.get_batch(0, Fork::Osaka).await, Ok(Some(_)));

        let started = store.init().await;

        if is_readable {
            assert!(started.is_ok(), "{table}: {started:?}");
            assert_eq!(left, before[0], "{table}");
        } else {
            assert!(
                matches!(started, Err(RollupStoreError::MissingGenesisBatch)),
                "{table}: {started:?}"
            );
            needed.push(table.as_str());
        }
        assert_eq!(stored(&store, 0).await?, left, "{table}");
        assert_eq!(stored(&store, 1).await?, before[1], "{table}");
    }
    needed.sort();
    let expected = [
        "blocks",
        "l2_rolling_hashes",
        "non_privileged_transactions",
        "privileged_transactions",
        "state_roots",
    ];
    assert_eq!(needed, expected);
    Ok(())
}

/// It is there, so nothing says that the store isn't a complete one until the batch is read.
#[tokio::test]
async fn a_store_whose_first_batch_can_not_be_read_does_not_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (table, column) in [
        ("state_roots", "state_root"),
        ("privileged_transactions", "transactions_hash"),
        ("non_privileged_transactions", "transactions"),
        ("l2_rolling_hashes", "value"),
        // The ones that it doesn't need to have.
        ("last_block_hashes", "last_block_hash"),
        ("commit_txs", "commit_tx"),
        ("verify_txs", "verify_tx"),
        ("l1_messages", "message_hash"),
        ("balance_diffs", "value"),
        ("blob_bundles", "blob_bundle"),
    ] {
        let path = dir.path().join(table);
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
        store.init().await?;
        seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
        let before = stored(&store, 1).await?;
        let database = SQLStore::new(&path)?;
        let insert = format!("INSERT INTO {table} (batch) VALUES (0) ON CONFLICT DO NOTHING");
        database.query(&insert, ()).await?;
        let update = format!("UPDATE {table} SET {column} = x'00' WHERE batch = 0");
        database.query(&update, ()).await?;

        assert!(store.init().await.is_err(), "{table}");

        assert!(store.get_batch(0, Fork::Osaka).await.is_err(), "{table}");
        assert_eq!(stored(&store, 1).await?, before, "{table}");
    }
    Ok(())
}

/// Every node seals it with the genesis block and no other.
#[tokio::test]
async fn a_store_whose_first_batch_has_other_blocks_does_not_start() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (index, (statement, blocks)) in [
        ("INSERT INTO blocks VALUES (4, 0)", (0, 4)),
        ("UPDATE blocks SET block_number = 4 WHERE batch = 0", (4, 4)),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(index.to_string());
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
        store.init().await?;
        seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
        let before = [stored(&store, 0).await?, stored(&store, 1).await?];
        store.init().await?;
        SQLStore::new(&path)?.query(statement, ()).await?;

        let started = store.init().await;

        let (first, last) = blocks;
        assert!(
            matches!(started, Err(RollupStoreError::InvalidGenesisBatch(f, l)) if (f, l) == (first, last)),
            "{statement}: {started:?}"
        );
        assert_ne!(stored(&store, 0).await?, before[0], "{statement}");
        assert_eq!(stored(&store, 1).await?, before[1], "{statement}");
    }
    Ok(())
}

const OWN_SIGNATURE: Signature = Signature::repeat_byte(0xdd);

/// A batch is signed and proven after it is read, and it can be replaced in between.
#[tokio::test]
async fn signatures_and_proofs_are_only_stored_for_the_batch_that_they_are_of() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (ours, _) = own_batch();
    let signed = Batch {
        first_block: 2,
        ..ours
    };
    let replacements = [
        Batch {
            state_root: H256::repeat_byte(1),
            ..signed.clone()
        },
        Batch {
            first_block: 1,
            ..signed.clone()
        },
        Batch {
            last_block: 4,
            ..signed.clone()
        },
        Batch {
            last_block_hash: Some(H256::repeat_byte(1)),
            ..signed.clone()
        },
        Batch {
            last_block_hash: None,
            ..signed.clone()
        },
        // With the same blocks and state root.
        Batch {
            l1_in_messages_rolling_hash: H256::repeat_byte(1),
            ..signed.clone()
        },
        Batch {
            l2_in_message_rolling_hashes: vec![(1, H256::repeat_byte(1))],
            ..signed.clone()
        },
        Batch {
            balance_diffs: vec![BalanceDiff {
                chain_id: U256::one(),
                value: U256::one(),
                value_per_token: Vec::new(),
                message_hashes: Vec::new(),
            }],
            ..signed.clone()
        },
        signed.clone(),
    ];
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        let store_both = async |generation, byte| -> Result<bool> {
            let signature = Signature::repeat_byte(byte);
            let is_signed = store.store_signature_by_batch(1, generation, signature);
            let is_signed = is_signed.await?;
            let is_proven = store
                .store_proof_by_batch_and_type(1, generation, ProverType::Exec, proof(byte))
                .await?;
            assert_eq!(is_signed, is_proven);
            Ok(is_signed)
        };
        // There is no batch.
        for generation in [0, 1] {
            assert!(!store_both(generation, 1).await?);
        }
        let read = async || {
            let read = store.get_batch_with_signature(1, Fork::Osaka).await?;
            anyhow::Ok(read.expect("the batch is sealed"))
        };

        for replacement in &replacements {
            for (former, new) in [(&signed, replacement), (replacement, &signed)] {
                store.seal_batch(former.clone()).await?;
                let (_, former_generation, signature) = read().await?;
                assert_eq!(signature, None);
                store.seal_batch(new.clone()).await?;

                let is_stored = store_both(former_generation, 1).await?;
                assert!(!is_stored, "{former:?} instead of {new:?}");
                assert_eq!(store.get_signature_by_batch(1).await?, None);
                assert_eq!(stored_proof(&store, 1).await?, None);

                let (_, generation, _) = read().await?;
                assert!(generation > former_generation);
                assert!(store_both(generation, 2).await?);
                assert!(!store_both(former_generation, 1).await?);
                assert_eq!(read().await?.2, Some(Signature::repeat_byte(2)));
                assert_eq!(stored_proof(&store, 1).await?, Some(2));
            }
        }
    }
    Ok(())
}

/// What was made for a batch can come after it is removed, and once there is another one too.
#[tokio::test]
async fn a_batch_does_not_have_the_generation_of_one_that_was_removed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        for is_reverted in [true, false] {
            let path = dir.path().join(format!("{is_reverted}"));
            let store = StoreRollup::new(&path, engine)?;
            store.init().await?;
            store.seal_batch(peers_batch(1, 1, 1)).await?;
            let mut removed = Vec::new();
            // Enough of them not to be in order by chance, if each one was random.
            for _ in 0..10 {
                store.seal_batch(peers_batch(2, 2, 2)).await?;
                let generation = store.get_seal_generation(2).await?;
                removed.push(generation.expect("it is sealed"));
                if is_reverted {
                    store.revert_to_batch(1).await?;
                } else {
                    store.seal_batch(peers_batch(1, 1, 1)).await?;
                }
                assert_eq!(store.get_seal_generation(2).await?, None);
                for generation in &removed {
                    let is_stored = store.store_signature_by_batch(2, *generation, OWN_SIGNATURE);
                    assert!(!is_stored.await?);
                }
            }
            assert!(removed.is_sorted_by(|former, next| former < next));
        }
    }
    Ok(())
}

/// The next generation doesn't fit in the database.
#[tokio::test]
async fn a_batch_without_a_generation_of_its_own_is_not_sealed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    seal_complete_batch(&store, peers_batch(1, 1, 3)).await?;
    seal_complete_batch(&store, peers_batch(2, 4, 5)).await?;
    let database = SQLStore::new(&path)?;
    let last = i64::MAX;
    for statement in [
        format!("UPDATE seal_generations SET generation = {last}"),
        format!("INSERT INTO seal_generations VALUES (3, {last})"),
    ] {
        database.query(&statement, ()).await?;
    }
    let before = [stored(&store, 1).await?, stored(&store, 2).await?];

    let (ours, _) = own_batch();
    let input = prover_input(2);
    for sealed in [
        store.seal_batch(ours.clone()).await,
        store
            .seal_batch_with_prover_input(ours, "ours", input)
            .await,
        store
            .seal_next_batch(peers_batch(3, 6, 6), PEERS_SIGNATURE)
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(sealed, Err(RollupStoreError::NoSealGenerationLeft(_))),
            "{sealed:?}"
        );
        let after = [stored(&store, 1).await?, stored(&store, 2).await?];
        assert_eq!(after, before);
        assert_eq!(store.get_batch_number().await?, Some(2));
    }
    let mut generations = database
        .query("SELECT generation FROM seal_generations", ())
        .await?;
    while let Some(row) = generations.next().await? {
        assert_eq!(row.get::<i64>(0)?, last);
    }
    // The ones before it have one left.
    database
        .query(
            "UPDATE seal_generations SET generation = generation - 1",
            (),
        )
        .await?;
    store.seal_batch(peers_batch(1, 1, 3)).await?;
    assert_eq!(store.get_seal_generation(1).await?, Some(last as u64));
    Ok(())
}

/// A database of an older version has batches, and no generation of any.
#[tokio::test]
async fn a_batch_sealed_by_an_older_version_can_be_signed_and_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    store.seal_batch(peers_batch(1, 1, 1)).await?;
    SQLStore::new(&path)?
        .query("DROP TABLE seal_generations", ())
        .await?;

    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;

    assert_eq!(store.get_seal_generation(1).await?, Some(0));
    assert!(!store.store_signature_by_batch(1, 1, OWN_SIGNATURE).await?);
    assert!(store.store_signature_by_batch(1, 0, OWN_SIGNATURE).await?);
    let read = store.get_batch_with_signature(1, Fork::Osaka).await?;
    let (_, generation, signature) = read.expect("the batch is sealed");
    assert_eq!((generation, signature), (0, Some(OWN_SIGNATURE)));
    let store_proof = async |generation| {
        store
            .store_proof_by_batch_and_type(1, generation, ProverType::Exec, proof(1))
            .await
    };
    assert!(store_proof(0).await?);

    store.seal_batch(peers_batch(1, 1, 1)).await?;
    assert!(store.get_seal_generation(1).await? > Some(0));
    assert!(!store.store_signature_by_batch(1, 0, OWN_SIGNATURE).await?);
    assert!(!store_proof(0).await?);
    assert_eq!(stored_proof(&store, 1).await?, None);
    Ok(())
}

/// `block_signatures` and `batch_signatures` are read to send blocks and batches to peers.
#[tokio::test]
async fn a_malformed_signature_is_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    let block = H256::repeat_byte(1);
    store.store_signature_by_block(block, OWN_SIGNATURE).await?;
    assert!(seal_from_peer(&store, peers_batch(1, 1, 1)).await?);
    let signature = store.get_signature_by_block(block).await?;
    assert_eq!(signature, Some(OWN_SIGNATURE));
    let read = store.get_batch_with_signature(1, Fork::Osaka).await?;
    assert_eq!(read.and_then(|(_, _, s)| s), Some(PEERS_SIGNATURE));

    let database = SQLStore::new(&path)?;
    for length in [0, 64, 66] {
        for table in ["block_signatures", "batch_signatures"] {
            let update = format!("UPDATE {table} SET signature = zeroblob({length})");
            database.query(&update, ()).await?;
        }
        for error in [
            store.get_signature_by_block(block).await.map(|_| ()),
            store.get_signature_by_batch(1).await.map(|_| ()),
            store
                .get_batch_with_signature(1, Fork::Osaka)
                .await
                .map(|_| ()),
        ] {
            assert!(
                matches!(error, Err(RollupStoreError::Custom(_))),
                "{length} bytes: {error:?}"
            );
        }
    }
    Ok(())
}

/// The numbers of the batches are integers of 64 bits with a sign in the database.
#[tokio::test]
async fn reverting_to_the_largest_batches_keeps_the_ones_up_to_them() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let largest = i64::MAX as u64;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        store.init().await?;
        store.seal_batch(peers_batch(1, 1, 1)).await?;
        store.seal_batch(peers_batch(largest, 2, 2)).await?;

        for last_kept in [u64::MAX, largest + 1, largest] {
            store.revert_to_batch(last_kept).await?;
            assert_eq!(store.get_batch_number().await?, Some(largest));
        }
        store.revert_to_batch(largest - 1).await?;
        assert_eq!(store.get_batch_number().await?, Some(1));
        assert_eq!(store.get_batch_number_by_block(2).await?, None);
    }
    Ok(())
}

/// Whether the batch is still the signed one is known once nobody else can replace it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signature_waits_for_the_batch_that_is_being_sealed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    let (ours, _) = own_batch();
    store.seal_batch(ours).await?;
    let generation = store.get_seal_generation(1).await?;
    let generation = generation.expect("it is sealed");
    let committer = SQLStore::new(&path)?;
    committer.query("BEGIN IMMEDIATE", ()).await?;

    let signing = tokio::spawn({
        let store = store.clone();
        async move {
            store
                .store_signature_by_batch(1, generation, OWN_SIGNATURE)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for statement in [
        "UPDATE seal_generations SET generation = generation + 1 WHERE batch = 1",
        "COMMIT",
    ] {
        committer.query(statement, ()).await?;
    }

    assert!(!signing.await??);
    assert_eq!(store.get_signature_by_batch(1).await?, None);
    Ok(())
}

/// Everything that is in a batch comes from the same one, and so do the signature and the generation.
#[test]
fn a_batch_is_read_along_with_its_own_signature() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Each one has a different value of everything, and a signature that tells which one it is.
    let batch = |byte: u8| {
        let hash = H256::repeat_byte(byte);
        let batch = Batch {
            number: 1,
            first_block: 1,
            last_block: byte.into(),
            last_block_hash: Some(hash),
            state_root: hash,
            l1_in_messages_rolling_hash: hash,
            l2_in_message_rolling_hashes: vec![(byte.into(), hash)],
            l1_out_message_hashes: vec![hash],
            non_privileged_transactions: byte.into(),
            balance_diffs: vec![BalanceDiff {
                chain_id: U256::from(byte),
                value: U256::from(byte),
                value_per_token: Vec::new(),
                message_hashes: vec![hash],
            }],
            blobs_bundle: BlobsBundle {
                version: 1,
                ..Default::default()
            },
            commit_tx: Some(hash),
            verify_tx: Some(hash),
        };
        (batch, Signature::repeat_byte(byte))
    };
    for (engine, reads) in [
        (EngineTypeRollup::InMemory, 20_000),
        (EngineTypeRollup::SQL, 400),
    ] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        block_on(store.init())?;
        block_on(store.seal_batch(batch(1).0))?;
        let first_generation = block_on(store.get_seal_generation(1))?;
        let first_generation = first_generation.expect("it is sealed");
        let one_ended = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let committer = scope.spawn(|| -> Result<()> {
                let _ended = SetWhenDropped(&one_ended);
                while !one_ended.load(Ordering::SeqCst) {
                    for byte in [2, 1] {
                        let (batch, signature) = batch(byte);
                        block_on(store.seal_batch(batch))?;
                        let generation = block_on(store.get_seal_generation(1))?;
                        let generation = generation.expect("it is sealed");
                        let store_signature =
                            store.store_signature_by_batch(1, generation, signature);
                        assert!(block_on(store_signature)?);
                    }
                }
                Ok(())
            });
            let _ended = SetWhenDropped(&one_ended);
            let mut signed = 0;
            let mut done = 0;
            let mut deadline = None;
            // On a busy machine all these reads can be over before the committer has signed. Then
            // it gets another minute, unless it has failed.
            while done < reads || (signed == 0 && !committer.is_finished()) {
                if done >= reads {
                    let deadline = *deadline.get_or_insert_with(|| {
                        std::time::Instant::now() + std::time::Duration::from_secs(60)
                    });
                    if std::time::Instant::now() > deadline {
                        break;
                    }
                }
                done += 1;
                let read = block_on(store.get_batch_with_signature(1, Fork::Osaka))?;
                let (read_batch, generation, read_signature) =
                    read.expect("one of them is always there");
                let byte = read_batch.state_root.0[0];
                // They are sealed one after the other, and 1 is the first one.
                let sealed_before = generation - first_generation;
                assert_eq!(sealed_before % 2, u64::from(byte - 1));
                let (batch, signature) = batch(byte);
                assert_eq!(format!("{read_batch:?}"), format!("{batch:?}"));
                if read_signature.is_some() {
                    assert_eq!(read_signature, Some(signature));
                    signed += 1;
                }
            }
            drop(_ended);
            committer.join().expect("the thread of the committer")?;
            assert!(signed > 0, "none of them was signed");
            anyhow::Ok(())
        })?;
    }
    Ok(())
}

/// Otherwise every sealed batch would read the blocks of all the ones before it.
#[tokio::test]
async fn the_blocks_of_a_batch_are_found_with_an_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    // Databases of older versions don't have it.
    SQLStore::new(&path)?
        .query("DROP INDEX idx_blocks_batch", ())
        .await?
        .next()
        .await?;
    let store = SQLStore::new(&path)?;
    // A connection only sees that the schema changed when it reads the database, and `EXPLAIN`
    // doesn't.
    let mut blocks = store.query("SELECT * FROM blocks", ()).await?;
    assert!(blocks.next().await?.is_none());
    for query in [
        "DELETE FROM blocks WHERE batch >= 1",
        "SELECT * from blocks WHERE batch = 1 ORDER BY block_number ASC",
        "SELECT MAX(block_number) FROM blocks WHERE batch = 1",
    ] {
        let mut rows = store
            .query(format!("EXPLAIN QUERY PLAN {query}").as_str(), ())
            .await?;
        let step = rows
            .next()
            .await?
            .map(|row| row.get_str(3).map(str::to_owned));
        let step = step.transpose()?.unwrap_or_default();
        assert!(
            step.starts_with("SEARCH blocks USING INDEX idx_blocks_batch"),
            "{query}: {step}"
        );
    }
    Ok(())
}

/// One can be left of another batch with the same number, and provers would get it for this one.
#[tokio::test]
async fn a_batch_does_not_get_a_prover_input_of_another() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (engine, name) in [
        (EngineTypeRollup::InMemory, "memory"),
        (EngineTypeRollup::SQL, "sql"),
    ] {
        for (seal, own_input) in [("from a peer", None), ("", None), ("with input", Some(3))] {
            let store = StoreRollup::new(&dir.path().join(format!("{name}{seal}")), engine)?;
            store.init().await?;
            for (number, version) in [(1, "old"), (1, "new"), (2, "old")] {
                store
                    .store_prover_input_by_batch_and_version(number, version, prover_input(1))
                    .await?;
            }
            // It isn't sealed, so nothing is deleted.
            assert!(!seal_from_peer(&store, peers_batch(1, 2, 2)).await?);
            for version in ["old", "new"] {
                assert_eq!(stored_input(&store, 1, version).await?, Some(1));
            }

            let batch = peers_batch(1, 1, 1);
            match own_input {
                Some(input) => {
                    store
                        .seal_batch_with_prover_input(batch, "new", prover_input(input))
                        .await?;
                }
                None if seal.is_empty() => store.seal_batch(batch).await?,
                None => assert!(seal_from_peer(&store, batch).await?),
            }

            assert_eq!(stored_input(&store, 1, "old").await?, None);
            assert_eq!(stored_input(&store, 1, "new").await?, own_input);
            assert_eq!(stored_input(&store, 2, "old").await?, None);
        }
    }
    Ok(())
}

#[tokio::test]
async fn the_prover_inputs_of_another_batch_stay_if_the_new_one_is_not_sealed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    store
        .store_prover_input_by_batch_and_version(1, "old", prover_input(1))
        .await?;
    // It is the last one to be written.
    SQLStore::new(&path)?
        .query("DROP TABLE verify_txs", ())
        .await?
        .next()
        .await?;

    let batch = Batch {
        verify_tx: Some(H256::repeat_byte(1)),
        ..peers_batch(1, 1, 1)
    };
    assert!(seal_from_peer(&store, batch).await.is_err());

    assert!(!store.contains_batch(&1).await?);
    assert_eq!(stored_input(&store, 1, "old").await?, Some(1));
    Ok(())
}

/// The check that nothing is sealed with its number is done when the batch is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_from_a_peer_waits_for_the_one_being_sealed_here() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    let committer = SQLStore::new(&path)?;
    committer.query("BEGIN IMMEDIATE", ()).await?;

    let from_peer = tokio::spawn({
        let store = store.clone();
        async move { seal_from_peer(&store, peers_batch(1, 1, 2)).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for statement in [
        "INSERT INTO blocks VALUES (3, 1), (1, 1), (2, 1)",
        "INSERT INTO state_roots VALUES (1, zeroblob(32))",
        "INSERT INTO last_block_hashes VALUES (1, zeroblob(32))",
        "INSERT INTO batch_prover_input VALUES (1, 'ours', x'00')",
        "COMMIT",
    ] {
        committer.query(statement, ()).await?;
    }

    assert!(!from_peer.await??);
    let blocks = store.get_block_numbers_by_batch(1).await?;
    assert_eq!(blocks, Some(vec![1, 2, 3]));
    let last_block_hash = store.get_last_block_hash_by_batch(1).await?;
    assert_eq!(last_block_hash, Some(H256::zero()));
    let mut inputs = committer
        .query("SELECT * FROM batch_prover_input WHERE batch = 1", ())
        .await?;
    assert!(inputs.next().await?.is_some());
    Ok(())
}

/// Tells the other threads that this one ended, even if it panicked or returned an error.
struct SetWhenDropped<'a>(&'a AtomicBool);

impl Drop for SetWhenDropped<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Whichever is first, this node's batch is the one that stays, with its prover input.
#[test]
fn a_batch_from_a_peer_and_one_of_this_node_are_not_mixed() -> Result<()> {
    let mut stores = Vec::new();
    for _ in 0..5_000 {
        let store = StoreRollup::new(Path::new(""), EngineTypeRollup::InMemory)?;
        block_on(store.init())?;
        stores.push(store);
    }
    let arrivals = AtomicUsize::new(0);
    let one_ended = AtomicBool::new(false);
    // Both threads get to each store at about the same time, this one some spins later. If the
    // other one ended, there is nobody to wait for.
    let meet = |index: usize, spins: usize| {
        arrivals.fetch_add(1, Ordering::SeqCst);
        while arrivals.load(Ordering::SeqCst) < 2 * (index + 1) && !one_ended.load(Ordering::SeqCst)
        {
            std::thread::yield_now();
        }
        for _ in 0..spins {
            std::hint::spin_loop();
        }
    };

    std::thread::scope(|scope| {
        let from_peer = scope.spawn(|| -> Result<()> {
            let _ended = SetWhenDropped(&one_ended);
            for (index, store) in stores.iter().enumerate() {
                let theirs = peers_batch(1, 1, 3);
                meet(index, index % 500);
                block_on(seal_from_peer(store, theirs))?;
            }
            Ok(())
        });
        let _ended = SetWhenDropped(&one_ended);
        for (index, store) in stores.iter().enumerate() {
            let (ours, _) = own_batch();
            meet(index, 0);
            block_on(store.seal_batch_with_prover_input(ours, "ours", prover_input(1)))?;
        }
        from_peer.join().expect("the thread of the peer")
    })?;

    let (_, last_block_hash) = own_batch();
    for store in &stores {
        let stored = block_on(store.get_last_block_hash_by_batch(1))?;
        assert_eq!(stored, last_block_hash);
        assert_eq!(block_on(stored_input(store, 1, "ours"))?, Some(1));
        assert_eq!(block_on(store.get_signature_by_batch(1))?, None);
    }
    Ok(())
}

/// The EXECUTE input of one block can be removed, and the other blocks with its number keep theirs.
#[tokio::test]
async fn execute_input_of_one_block_is_removed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let hash = H256::repeat_byte;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let store = StoreRollup::new(&dir.path().join("rollup_store"), engine)?;
        for (number, block_hash) in [(1, 1), (2, 2), (2, 0x22)] {
            let input = vec![block_hash];
            store
                .store_execute_input(number, hash(block_hash), input)
                .await?;
        }
        // The second time, and for a block without an input, there is nothing to remove.
        for block_hash in [2, 2, 3] {
            store.remove_execute_input(hash(block_hash)).await?;
        }
        for (block_hash, input) in [(1, Some(vec![1])), (2, None), (0x22, Some(vec![0x22]))] {
            let stored = store.get_execute_input(hash(block_hash)).await?;
            assert_eq!(stored, input, "{engine:?}, block {block_hash:#x}");
        }
    }
    Ok(())
}

/// The EXECUTE inputs are kept by block hash until they are pruned by block number, and the SQL
/// store has them after it is opened again.
#[tokio::test]
async fn execute_inputs_are_kept_until_they_are_pruned() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup_store");
    let hash = H256::repeat_byte;
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let mut store = StoreRollup::new(&path, engine)?;
        assert_eq!(store.get_execute_input(hash(1)).await?, None);
        // Two blocks can have the same number, if only one of them is canonical.
        for (number, block_hash) in [(1, 1), (2, 2), (2, 0x22), (3, 3)] {
            let input = vec![block_hash; 130_816];
            store
                .store_execute_input(number, hash(block_hash), input)
                .await?;
        }
        store.store_execute_input(3, hash(3), vec![0x33]).await?;
        if engine == EngineTypeRollup::SQL {
            drop(store);
            store = StoreRollup::new(&path, engine)?;
        }
        for (pruned, kept) in [(0, &[1, 2, 0x22, 3][..]), (1, &[2, 0x22, 3]), (2, &[3])] {
            store.prune_execute_inputs(pruned).await?;
            for block_hash in [1, 2, 0x22, 3] {
                let expected = match block_hash {
                    3 => vec![0x33],
                    _ => vec![block_hash; 130_816],
                };
                let expected = kept.contains(&block_hash).then_some(expected);
                let input = store.get_execute_input(hash(block_hash)).await?;
                assert_eq!(input, expected, "{engine:?}, block {block_hash:#x}");
            }
        }
    }
    Ok(())
}

fn batch(number: u64, first_block: u64, last_block: u64) -> Batch {
    Batch {
        number,
        first_block,
        last_block,
        ..Default::default()
    }
}

#[tokio::test]
async fn only_the_batch_after_the_last_sealed_one_is_sealed_next() -> Result<()> {
    let [by_leader, by_former_leader] = [Signature::repeat_byte(1), Signature::repeat_byte(2)];
    let dir = tempfile::tempdir()?;
    for (engine, file) in [
        (EngineTypeRollup::InMemory, "memory"),
        (EngineTypeRollup::SQL, "rollup.db"),
    ] {
        let store = StoreRollup::new(&dir.path().join(file), engine)?;
        assert!(!store.seal_next_batch(batch(0, 0, 0), by_leader).await?);
        assert!(!store.contains_batch(&0).await?);
        store.init().await?;

        // The second one leaves block 1 out.
        for batch in [batch(2, 1, 2), batch(1, 2, 2), batch(0, 1, 1)] {
            let number = batch.number;
            assert!(!store.seal_next_batch(batch, by_leader).await?);
            assert_eq!(store.get_batch_number().await?, Some(0));
            assert_eq!(store.get_signature_by_batch(number).await?, None);
        }
        assert!(store.seal_next_batch(batch(1, 1, 2), by_leader).await?);

        // Already sealed.
        let again = store.seal_next_batch(batch(1, 1, 3), by_former_leader);
        assert!(!again.await?);
        let blocks = store.get_block_numbers_by_batch(1).await?;
        assert_eq!(blocks, Some(vec![1, 2]));
        assert_eq!(store.get_signature_by_batch(1).await?, Some(by_leader));

        // Has a block of the first one.
        assert!(!store.seal_next_batch(batch(2, 2, 3), by_leader).await?);
        assert!(store.seal_next_batch(batch(2, 3, 3), by_leader).await?);
        assert_eq!(store.get_batch_number().await?, Some(2));
    }
    Ok(())
}

/// Batches are also synced from L1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_is_not_sealed_over_one_sealed_meanwhile() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup.db");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    let other = SQLStore::new(&path)?;
    other.query("BEGIN IMMEDIATE", ()).await?;

    let sealing = tokio::spawn({
        let store = store.clone();
        async move {
            store
                .seal_next_batch(batch(1, 1, 1), Signature::repeat_byte(1))
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for statement in [
        "INSERT INTO blocks VALUES (1, 1), (2, 1)",
        "INSERT INTO state_roots VALUES (1, zeroblob(32))",
        "COMMIT",
    ] {
        other.query(statement, ()).await?;
    }

    assert!(!sealing.await??);
    let blocks = store.get_block_numbers_by_batch(1).await?;
    assert_eq!(blocks, Some(vec![1, 2]));
    assert_eq!(store.get_signature_by_batch(1).await?, None);
    Ok(())
}

#[tokio::test]
async fn a_stored_signature_with_another_length_is_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup.db");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    let (block, signature) = (H256::repeat_byte(1), Signature::repeat_byte(2));
    store.init().await?;
    store.store_signature_by_block(block, signature).await?;
    let batch = Batch {
        number: 1,
        first_block: 1,
        last_block: 1,
        ..Default::default()
    };
    assert!(store.seal_next_batch(batch, signature).await?);
    assert_eq!(store.get_signature_by_block(block).await?, Some(signature));
    assert_eq!(store.get_signature_by_batch(1).await?, Some(signature));

    let database = SQLStore::new(&path)?;
    for length in [0, 64, 66] {
        for table in ["block_signatures", "batch_signatures"] {
            let update = format!("UPDATE {table} SET signature = zeroblob({length})");
            database.query(&update, ()).await?;
        }
        assert!(store.get_signature_by_block(block).await.is_err());
        assert!(store.get_signature_by_batch(1).await.is_err());
    }
    Ok(())
}

fn fee_config(byte: u8) -> FeeConfig {
    FeeConfig {
        base_fee_vault: Some(Address::repeat_byte(byte)),
        ..Default::default()
    }
}

/// Which of the ones of [`fee_config`] a block has.
async fn stored_fee_config(store: &StoreRollup, hash: H256) -> Result<Option<u8>> {
    let fee_config = store.get_fee_config_by_block(hash).await?;
    Ok(fee_config.map(|fee_config| fee_config.base_fee_vault.expect("a vault").0[0]))
}

/// It is stored before the block is canonical, and there can be another one at its height.
#[tokio::test]
async fn the_fee_config_of_a_block_is_not_the_one_of_another_at_its_height() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let [canonical, other, missing] = [1, 2, 3].map(H256::repeat_byte);
    for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
        let path = dir.path().join("rollup.db");
        let mut store = StoreRollup::new(&path, engine)?;
        for (block, byte) in [(canonical, 1), (other, 2)] {
            store
                .store_fee_config_by_block(block, fee_config(byte))
                .await?;
        }

        if engine == EngineTypeRollup::SQL {
            store = StoreRollup::new(&path, engine)?;
        }

        assert_eq!(stored_fee_config(&store, canonical).await?, Some(1));
        assert_eq!(stored_fee_config(&store, other).await?, Some(2));
        assert_eq!(stored_fee_config(&store, missing).await?, None);
        // The last one that is stored for a block is the one that stays.
        store
            .store_fee_config_by_block(other, fee_config(3))
            .await?;
        assert_eq!(stored_fee_config(&store, canonical).await?, Some(1));
        assert_eq!(stored_fee_config(&store, other).await?, Some(3));
    }
    Ok(())
}

/// Stores a fee config as older versions did, by the number of the block.
async fn store_by_number(store: &StoreRollup, path: &Path, number: u64, byte: u8) -> Result<()> {
    let database = SQLStore::new(path)?;
    store
        .store_fee_config_by_block(H256::zero(), fee_config(byte))
        .await?;
    for statement in [
        format!("INSERT INTO fee_config SELECT {number}, fee_config FROM fee_configs_by_hash"),
        "DELETE FROM fee_configs_by_hash".to_owned(),
    ] {
        database.query(&statement, ()).await?;
    }
    Ok(())
}

async fn count(database: &SQLStore, table: &str) -> Result<i64> {
    let query = format!("SELECT COUNT(*) FROM {table}");
    let row = database.query(&query, ()).await?.next().await?;
    Ok(row.expect("a count").get(0)?)
}

/// Older versions only stored it by number. Another block can replace the one that it was of, and L1
/// doesn't have the fee config of the new one.
#[tokio::test]
async fn the_fee_configs_of_an_older_version_are_only_of_the_blocks_canonical_at_the_upgrade()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup.db");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    let database = SQLStore::new(&path)?;
    for number in [4, 5, 6, 7] {
        store_by_number(&store, &path, number, number as u8).await?;
    }
    let [four, five, six, replacement] = [4, 5, 6, 8].map(H256::repeat_byte);
    // It has its own already.
    store.store_fee_config_by_block(four, fee_config(1)).await?;

    // The node stopped before it made block 7 canonical.
    let canonical = |number| {
        Ok(match number {
            4 => Some(four),
            5 => Some(five),
            6 => Some(six),
            _ => None,
        })
    };
    assert_eq!(stored_fee_config(&store, five).await?, None);
    assert_eq!(store.move_fee_configs_by_number(canonical).await?, 3);

    for is_restarted in [false, true] {
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
        if is_restarted {
            // The blocks are other ones since.
            let replaced = |_| Ok(Some(replacement));
            assert_eq!(store.move_fee_configs_by_number(replaced).await?, 0);
        }
        for (block, byte) in [
            (four, Some(1)),
            (five, Some(5)),
            (six, Some(6)),
            (replacement, None),
        ] {
            assert_eq!(stored_fee_config(&store, block).await?, byte);
        }
        assert_eq!(count(&database, "fee_config").await?, 0);
        assert_eq!(count(&database, "fee_configs_by_hash").await?, 3);
    }
    Ok(())
}

/// There can be too many for a single transaction, and what one of them moved stays.
#[tokio::test]
async fn moving_the_fee_configs_of_an_older_version_goes_on_where_it_stopped() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup.db");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    let database = SQLStore::new(&path)?;
    let blocks = 25_000_u64;
    store_by_number(&store, &path, 1, 3).await?;
    let insert = format!(
        "WITH RECURSIVE numbers(number) AS (
             SELECT 2 UNION ALL SELECT number + 1 FROM numbers WHERE number < {blocks}
         )
         INSERT INTO fee_config SELECT number, (SELECT fee_config FROM fee_config) FROM numbers"
    );
    database.query(&insert, ()).await?;
    assert_eq!(count(&database, "fee_config").await?, blocks as i64);

    let stopped = store
        .move_fee_configs_by_number(|number| match number {
            15_000 => Err(RollupStoreError::Custom("stopped".to_owned())),
            _ => Ok(Some(H256::from_low_u64_be(number))),
        })
        .await;
    assert!(stopped.is_err());
    let left = count(&database, "fee_config").await?;
    assert!(0 < left && left < blocks as i64, "{left}");
    let moved = count(&database, "fee_configs_by_hash").await?;
    assert_eq!(moved + left, blocks as i64);

    let canonical = |number| Ok(Some(H256::from_low_u64_be(number)));
    assert_eq!(
        store.move_fee_configs_by_number(canonical).await?,
        left as u64
    );
    assert_eq!(count(&database, "fee_config").await?, 0);
    for number in [1, 10_000, 10_001, 15_000, blocks] {
        let block = H256::from_low_u64_be(number);
        assert_eq!(stored_fee_config(&store, block).await?, Some(3));
    }
    Ok(())
}

#[tokio::test]
async fn a_state_root_with_a_wrong_length_is_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rollup.db");
    let store = StoreRollup::new(&path, EngineTypeRollup::SQL)?;
    store.init().await?;
    assert_eq!(store.get_state_root_by_batch(0).await?, Some(H256::zero()));
    let database = SQLStore::new(&path)?;
    for length in [0, 31, 33] {
        let update = format!("UPDATE state_roots SET state_root = zeroblob({length})");
        database.query(&update, ()).await?;

        let state_root = store.get_state_root_by_batch(0).await;

        assert!(
            matches!(state_root, Err(RollupStoreError::Custom(_))),
            "{length} bytes: {state_root:?}"
        );
    }
    Ok(())
}
