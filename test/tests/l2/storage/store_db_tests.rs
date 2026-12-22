use anyhow::Result;
use ethrex_common::H256;
use ethrex_storage_rollup::{EngineTypeRollup, SQLStore, StoreRollup};

#[tokio::test]
async fn test_schema_tables() -> Result<()> {
    let store = SQLStore::new(":memory:")?;
    let tables = [
        "blocks",
        "l1_messages",
        "privileged_transactions",
        "state_roots",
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
