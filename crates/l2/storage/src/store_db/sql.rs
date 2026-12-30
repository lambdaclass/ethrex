use std::{fmt::Debug, path::Path, sync::Arc, time::Duration};
use tokio::sync::Mutex;

use crate::{
    RollupStoreError,
    api::{CanonicalHash, StoreEngineRollup},
    prover_input,
    store_db::next_seal_generation,
};
use ethereum_types::U256;
use ethrex_common::{
    H256,
    types::{
        AccountUpdate, Blob, BlockNumber, balance_diff::AssetDiff, balance_diff::BalanceDiff,
        batch::Batch, fee_config::FeeConfig,
    },
};
use ethrex_l2_common::prover::{ProverInputData, ProverOutput, ProverType};

use libsql::{
    Builder, Connection, Database, Row, Rows, Transaction, TransactionBehavior, Value,
    params::{IntoParams, Params},
};

/// ### SQLStore
/// - `read_conn`: a connection to the database to be used for read only statements
/// - `write_conn`: a connection to the database to be used for writing, protected by a Mutex to enforce a maximum of 1 writer.
///   If writes are done using the read only connection `SQLite failure: database is locked` problems will arise
/// - `database`: opens the connections for reads that have to be consistent with each other
pub struct SQLStore {
    database: Arc<Database>,
    read_conn: Connection,
    write_conn: Arc<Mutex<Connection>>,
}

impl Debug for SQLStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SQLStore")
    }
}

/// The tables with what is stored for each batch, which goes away with it.
const BATCH_TABLES: [&str; 14] = [
    "blocks",
    "l1_messages",
    "l2_rolling_hashes",
    "balance_diffs",
    "privileged_transactions",
    "non_privileged_transactions",
    "state_roots",
    "last_block_hashes",
    "blob_bundles",
    "commit_txs",
    "verify_txs",
    "batch_proofs",
    "batch_signatures",
    "batch_prover_input",
];

/// Whether the batch with the number `?1` that is sealed is the one with the generation `?2`, as a
/// condition for a row of `state_roots`. See [`StoreEngineRollup::get_seal_generation`].
const IS_SEALED: &str = "batch = ?1
    AND COALESCE((SELECT generation FROM seal_generations WHERE batch = ?1), 0) = ?2";

const DB_SCHEMA: [&str; 28] = [
    "CREATE TABLE IF NOT EXISTS blocks (block_number INT PRIMARY KEY, batch INT)",
    "CREATE INDEX IF NOT EXISTS idx_blocks_batch ON blocks (batch)",
    "CREATE TABLE IF NOT EXISTS l1_messages (batch INT, idx INT, message_hash BLOB, PRIMARY KEY (batch, idx))",
    "CREATE TABLE IF NOT EXISTS l2_rolling_hashes (batch INT PRIMARY KEY, value BLOB)",
    "CREATE TABLE IF NOT EXISTS balance_diffs (batch INT, chain_id BLOB, value BLOB, message_hashes BLOB, value_per_token BLOB, PRIMARY KEY (batch, chain_id))",
    "CREATE TABLE IF NOT EXISTS privileged_transactions (batch INT PRIMARY KEY, transactions_hash BLOB)",
    "CREATE TABLE IF NOT EXISTS non_privileged_transactions (batch INT PRIMARY KEY, transactions INT)",
    "CREATE TABLE IF NOT EXISTS state_roots (batch INT PRIMARY KEY, state_root BLOB)",
    "CREATE TABLE IF NOT EXISTS last_block_hashes (batch INT PRIMARY KEY, last_block_hash BLOB)",
    // Its rows stay when the batches are removed, for the next ones to have other generations.
    "CREATE TABLE IF NOT EXISTS seal_generations (batch INT PRIMARY KEY, generation INT)",
    "CREATE TABLE IF NOT EXISTS blob_bundles (batch INT, idx INT, blob_bundle BLOB, PRIMARY KEY (batch, idx))",
    "CREATE TABLE IF NOT EXISTS account_updates (block_number INT PRIMARY KEY, updates BLOB)",
    "CREATE TABLE IF NOT EXISTS commit_txs (batch INT PRIMARY KEY, commit_tx BLOB)",
    "CREATE TABLE IF NOT EXISTS verify_txs (batch INT PRIMARY KEY, verify_tx BLOB)",
    "CREATE TABLE IF NOT EXISTS operation_count (_id INT PRIMARY KEY, transactions INT, privileged_transactions INT, messages INT)",
    "INSERT INTO operation_count VALUES (0, 0, 0, 0) ON CONFLICT(_id) DO NOTHING",
    "CREATE TABLE IF NOT EXISTS latest_sent (_id INT PRIMARY KEY, batch INT, verified_at INT DEFAULT 0)",
    "INSERT INTO latest_sent (_id, batch) VALUES (0, 0) ON CONFLICT(_id) DO NOTHING",
    "CREATE TABLE IF NOT EXISTS batch_proofs (batch INT, prover_type INT, proof BLOB, PRIMARY KEY (batch, prover_type))",
    "CREATE TABLE IF NOT EXISTS block_signatures (block_hash BLOB PRIMARY KEY, signature BLOB)",
    "CREATE TABLE IF NOT EXISTS batch_signatures (batch INT PRIMARY KEY, signature BLOB)",
    "CREATE TABLE IF NOT EXISTS batch_prover_input (batch INT, prover_version TEXT, prover_input BLOB, PRIMARY KEY (batch, prover_version))",
    // Only read, for the blocks that older versions stored.
    "CREATE TABLE IF NOT EXISTS fee_config (block_number INT PRIMARY KEY, fee_config BLOB)",
    "CREATE TABLE IF NOT EXISTS fee_configs_by_hash (block_hash BLOB PRIMARY KEY, fee_config BLOB)",
    "CREATE TABLE IF NOT EXISTS latest_sent_to_aligned (_id INT PRIMARY KEY, batch INT, sent_at INT)",
    "INSERT INTO latest_sent_to_aligned VALUES (0, 0, 0) ON CONFLICT(_id) DO NOTHING",
    "CREATE TABLE IF NOT EXISTS execute_inputs (block_hash BLOB PRIMARY KEY, block_number INT, input BLOB)",
    "CREATE INDEX IF NOT EXISTS execute_inputs_block_number ON execute_inputs (block_number)",
];

impl SQLStore {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, RollupStoreError> {
        futures::executor::block_on(async {
            let db = Builder::new_local(path).build().await?;
            let write_conn = db.connect()?;
            // From libsql documentation:
            // Newly created connections currently have a default busy timeout of
            // 5000ms, but this may be subject to change.
            write_conn.busy_timeout(Duration::from_millis(5000))?;
            let store = SQLStore {
                read_conn: db.connect()?,
                write_conn: Arc::new(Mutex::new(write_conn)),
                database: Arc::new(db),
            };
            store.init_db().await?;
            Ok(store)
        })
    }

    async fn execute<T: IntoParams>(&self, sql: &str, params: T) -> Result<(), RollupStoreError> {
        let conn = self.write_conn.lock().await;
        conn.execute(sql, params).await?;
        Ok(())
    }

    #[doc(hidden)]
    /// Executes a raw SQL query.
    ///
    /// Exposed for testing - not part of the stable public API.
    pub async fn query<T: IntoParams>(
        &self,
        sql: &str,
        params: T,
    ) -> Result<Rows, RollupStoreError> {
        Ok(self.read_conn.query(sql, params).await?)
    }

    async fn init_db(&self) -> Result<(), RollupStoreError> {
        // We use WAL for better concurrency
        // "readers do not block writers and a writer does not block readers. Reading and writing can proceed concurrently"
        // https://sqlite.org/wal.html#concurrency
        // still a limit of only 1 writer is imposed by sqlite databases
        self.query("PRAGMA journal_mode=WAL;", ()).await?;
        // This is connection-local. A journal record can only be replayed if its fee
        // configuration survived the same power failure.
        self.execute("PRAGMA synchronous=FULL", ()).await?;

        // Create DB schema if not exists
        let empty_param = ().into_params()?;
        let queries = DB_SCHEMA
            .iter()
            .map(|v| (*v, empty_param.clone()))
            .collect();
        self.execute_in_tx(queries, None).await?;

        // Migration: add verified_at column to latest_sent if missing (existing DBs)
        let _ = self
            .execute(
                "ALTER TABLE latest_sent ADD COLUMN verified_at INT DEFAULT 0",
                (),
            )
            .await;

        Ok(())
    }

    /// Executes a set of queries in a SQL transaction
    /// if the db_tx parameter is Some then it uses that transaction and does not commit to the DB after execution
    /// if the db_tx parameter is None then it creates a transaction and commits to the DB after execution
    async fn execute_in_tx(
        &self,
        queries: Vec<(&str, Params)>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        if let Some(existing_tx) = db_tx {
            for (query, params) in queries {
                existing_tx.execute(query, params).await?;
            }
        } else {
            let conn = self.write_conn.lock().await;
            let tx = conn.transaction().await?;
            for (query, params) in queries {
                tx.execute(query, params).await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    async fn store_batch_number_by_block_in_tx(
        &self,
        block_number: u64,
        batch_number: u64,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![
            (
                "DELETE FROM blocks WHERE block_number = ?1",
                vec![block_number].into_params()?,
            ),
            (
                "INSERT INTO blocks VALUES (?1, ?2)",
                vec![block_number, batch_number].into_params()?,
            ),
        ];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_l1_message_hashes_by_batch_in_tx(
        &self,
        batch_number: u64,
        message_hashes: Vec<H256>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let mut queries = vec![(
            "DELETE FROM l1_messages WHERE batch = ?1",
            vec![batch_number].into_params()?,
        )];
        for (index, hash) in message_hashes.iter().enumerate() {
            let index = u64::try_from(index)
                .map_err(|e| RollupStoreError::Custom(format!("conversion error: {e}")))?;
            queries.push((
                "INSERT INTO l1_messages VALUES (?1, ?2, ?3)",
                (batch_number, index, Vec::from(hash.to_fixed_bytes())).into_params()?,
            ));
        }
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_non_privileged_transactions_by_batch_in_tx(
        &self,
        batch_number: u64,
        non_privileged_transactions: u64,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![(
            "INSERT OR REPLACE INTO non_privileged_transactions VALUES (?1, ?2)",
            (batch_number, non_privileged_transactions).into_params()?,
        )];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_balance_diffs_by_batch_in_tx(
        &self,
        batch_number: u64,
        balance_diffs: Vec<BalanceDiff>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let mut queries = vec![(
            "DELETE FROM balance_diffs WHERE batch = ?1",
            vec![batch_number].into_params()?,
        )];
        for balance_diff in balance_diffs {
            queries.push((
                "INSERT INTO balance_diffs VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    batch_number,
                    Vec::from(balance_diff.chain_id.to_big_endian()),
                    Vec::from(balance_diff.value.to_big_endian()),
                    balance_diff
                        .message_hashes
                        .iter()
                        .flat_map(|h| h.to_fixed_bytes())
                        .collect::<Vec<u8>>(),
                    bincode::serialize(&balance_diff.value_per_token).map_err(|e| {
                        RollupStoreError::Custom(format!(
                            "Failed to serialize balance_diff value_per_token: {e}"
                        ))
                    })?,
                )
                    .into_params()?,
            ));
        }
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_l2_rolling_hashes_by_batch_in_tx(
        &self,
        batch_number: u64,
        l2_rolling_hashes: Vec<(u64, H256)>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let serialized = bincode::serialize(&l2_rolling_hashes)?;
        let queries = vec![
            (
                "DELETE FROM l2_rolling_hashes WHERE batch = ?1",
                vec![batch_number].into_params()?,
            ),
            (
                "INSERT INTO l2_rolling_hashes VALUES (?1, ?2)",
                (batch_number, serialized).into_params()?,
            ),
        ];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_l1_in_messages_hash_by_batch_number_in_tx(
        &self,
        batch_number: u64,
        l1_in_messages_hash: H256,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![
            (
                "DELETE FROM privileged_transactions WHERE batch = ?1",
                vec![batch_number].into_params()?,
            ),
            (
                "INSERT INTO privileged_transactions VALUES (?1, ?2)",
                (
                    batch_number,
                    Vec::from(l1_in_messages_hash.to_fixed_bytes()),
                )
                    .into_params()?,
            ),
        ];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_state_root_by_batch_number_in_tx(
        &self,
        batch_number: u64,
        state_root: H256,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![
            (
                "DELETE FROM state_roots WHERE batch = ?1",
                vec![batch_number].into_params()?,
            ),
            (
                "INSERT INTO state_roots VALUES (?1, ?2)",
                (batch_number, Vec::from(state_root.to_fixed_bytes())).into_params()?,
            ),
        ];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_last_block_hash_by_batch_in_tx(
        &self,
        batch_number: u64,
        last_block_hash: H256,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![(
            "INSERT OR REPLACE INTO last_block_hashes VALUES (?1, ?2)",
            (batch_number, Vec::from(last_block_hash.to_fixed_bytes())).into_params()?,
        )];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_blob_bundle_by_batch_number_in_tx(
        &self,
        batch_number: u64,
        blobs: Vec<Blob>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let mut queries = vec![(
            "DELETE FROM blob_bundles WHERE batch = ?1",
            vec![batch_number].into_params()?,
        )];
        for (index, blob) in blobs.iter().enumerate() {
            let index = u64::try_from(index)
                .map_err(|e| RollupStoreError::Custom(format!("conversion error: {e}")))?;
            queries.push((
                "INSERT INTO blob_bundles VALUES (?1, ?2, ?3)",
                (batch_number, index, blob.to_vec()).into_params()?,
            ));
        }
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_commit_tx_by_batch_in_tx(
        &self,
        batch_number: u64,
        commit_tx: H256,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![(
            "INSERT OR REPLACE INTO commit_txs VALUES (?1, ?2)",
            (batch_number, Vec::from(commit_tx.to_fixed_bytes())).into_params()?,
        )];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_verify_tx_by_batch_in_tx(
        &self,
        batch_number: u64,
        verify_tx: H256,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries = vec![(
            "INSERT OR REPLACE INTO verify_txs VALUES (?1, ?2)",
            (batch_number, Vec::from(verify_tx.to_fixed_bytes())).into_params()?,
        )];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_account_updates_by_block_number_in_tx(
        &self,
        block_number: BlockNumber,
        account_updates: Vec<AccountUpdate>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let serialized = bincode::serialize(&account_updates)?;
        let queries = vec![
            (
                "DELETE FROM account_updates WHERE block_number = ?1",
                vec![block_number].into_params()?,
            ),
            (
                "INSERT INTO account_updates VALUES (?1, ?2)",
                (block_number, serialized).into_params()?,
            ),
        ];
        self.execute_in_tx(queries, db_tx).await
    }

    async fn store_block_numbers_by_batch_in_tx(
        &self,
        batch_number: u64,
        block_numbers: Vec<BlockNumber>,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        for block_number in block_numbers {
            self.store_batch_number_by_block_in_tx(block_number, batch_number, db_tx)
                .await?;
        }
        Ok(())
    }

    async fn store_prover_input_by_batch_and_version_in_tx(
        &self,
        batch_number: u64,
        prover_version: &str,
        prover_input: ProverInputData,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let prover_input_bytes = prover_input::encode(&prover_input).map_err(|e| {
            RollupStoreError::Custom(format!("Failed to serialize prover input: {e}"))
        })?;

        let queries = vec![(
            "INSERT OR REPLACE INTO batch_prover_input VALUES (?1, ?2, ?3)",
            (batch_number, prover_version, prover_input_bytes).into_params()?,
        )];

        self.execute_in_tx(queries, db_tx).await
    }

    /// Deletes everything that is stored for the batches whose number compares like this with `?1`,
    /// which is `batch_number`.
    async fn delete_batches_in_tx(
        &self,
        comparison: &str,
        batch_number: u64,
        db_tx: Option<&Transaction>,
    ) -> Result<(), RollupStoreError> {
        let queries =
            BATCH_TABLES.map(|table| format!("DELETE FROM {table} WHERE batch {comparison} ?1"));
        let queries = queries
            .iter()
            .map(|query| Ok((query.as_str(), [batch_number].into_params()?)))
            .collect::<Result<_, RollupStoreError>>()?;
        self.execute_in_tx(queries, db_tx).await
    }

    /// Whether everything that reading batch 0 needs is stored. Returns an error if any of it can't
    /// be read.
    async fn has_genesis_batch(&self) -> Result<bool, RollupStoreError> {
        Ok(self.get_block_numbers_by_batch(0).await?.is_some()
            && self.get_state_root_by_batch_number(0).await?.is_some()
            && self
                .get_l1_in_messages_rolling_hash_by_batch_number(0)
                .await?
                .is_some()
            && self
                .get_non_privileged_transactions_by_batch(0)
                .await?
                .is_some()
            && self
                .get_l2_in_message_rolling_hashes_by_batch(0)
                .await?
                .is_some())
    }

    /// The same store, but what it reads comes from this connection.
    fn reading_from(&self, read_conn: Connection) -> Self {
        Self {
            database: self.database.clone(),
            read_conn,
            write_conn: self.write_conn.clone(),
        }
    }

    async fn seal_batch_in_tx(
        &self,
        batch: Batch,
        transaction: &Transaction,
    ) -> Result<(), RollupStoreError> {
        // The transaction has the write lock already, so nobody else can seal a batch in between.
        let last_generation = read_max(
            transaction,
            "SELECT MAX(generation) FROM seal_generations WHERE batch = ?1",
            [batch.number],
        )
        .await?;
        let seal_generation = next_seal_generation(batch.number, last_generation)?;
        // What is stored for its number, proofs and L1 transactions too, is of the batch it
        // replaces. The ones after that one go on from its last block, not from this one's.
        self.delete_batches_in_tx(">=", batch.number, Some(transaction))
            .await?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO seal_generations VALUES (?1, ?2)",
                [batch.number, seal_generation],
            )
            .await?;
        let blocks: Vec<u64> = (batch.first_block..=batch.last_block).collect();
        for block_number in blocks.iter() {
            self.store_batch_number_by_block_in_tx(*block_number, batch.number, Some(transaction))
                .await?;
        }
        self.store_block_numbers_by_batch_in_tx(batch.number, blocks, Some(transaction))
            .await?;
        self.store_l1_message_hashes_by_batch_in_tx(
            batch.number,
            batch.l1_out_message_hashes,
            Some(transaction),
        )
        .await?;
        self.store_balance_diffs_by_batch_in_tx(
            batch.number,
            batch.balance_diffs,
            Some(transaction),
        )
        .await?;
        self.store_l1_in_messages_hash_by_batch_number_in_tx(
            batch.number,
            batch.l1_in_messages_rolling_hash,
            Some(transaction),
        )
        .await?;
        self.store_non_privileged_transactions_by_batch_in_tx(
            batch.number,
            batch.non_privileged_transactions,
            Some(transaction),
        )
        .await?;
        self.store_l2_rolling_hashes_by_batch_in_tx(
            batch.number,
            batch.l2_in_message_rolling_hashes,
            Some(transaction),
        )
        .await?;
        self.store_blob_bundle_by_batch_number_in_tx(
            batch.number,
            batch.blobs_bundle.blobs,
            Some(transaction),
        )
        .await?;
        self.store_state_root_by_batch_number_in_tx(
            batch.number,
            batch.state_root,
            Some(transaction),
        )
        .await?;
        if let Some(last_block_hash) = batch.last_block_hash {
            self.store_last_block_hash_by_batch_in_tx(
                batch.number,
                last_block_hash,
                Some(transaction),
            )
            .await?;
        }
        if let Some(commit_tx) = batch.commit_tx {
            self.store_commit_tx_by_batch_in_tx(batch.number, commit_tx, Some(transaction))
                .await?;
        }
        if let Some(verify_tx) = batch.verify_tx {
            self.store_verify_tx_by_batch_in_tx(batch.number, verify_tx, Some(transaction))
                .await?;
        }
        Ok(())
    }
}

fn read_from_row_int(row: &Row, index: i32) -> Result<u64, RollupStoreError> {
    match row.get_value(index)? {
        Value::Integer(i) => {
            let val = i
                .try_into()
                .map_err(|e| RollupStoreError::Custom(format!("conversion error: {e}")))?;
            Ok(val)
        }
        _ => Err(RollupStoreError::SQLInvalidTypeError),
    }
}

fn read_from_row_blob(row: &Row, index: i32) -> Result<Vec<u8>, RollupStoreError> {
    match row.get_value(index)? {
        Value::Blob(vec) => Ok(vec),
        _ => Err(RollupStoreError::SQLInvalidTypeError),
    }
}

/// Reads a blob that has to be exactly 32 bytes long.
fn read_from_row_h256(row: &Row, index: i32) -> Result<H256, RollupStoreError> {
    h256_from_blob(&read_from_row_blob(row, index)?)
}

fn h256_from_blob(blob: &[u8]) -> Result<H256, RollupStoreError> {
    <[u8; 32]>::try_from(blob).map(H256).map_err(|_| {
        RollupStoreError::Custom(format!("expected a blob of 32 bytes, found {}", blob.len()))
    })
}

fn read_from_row_signature(
    row: &Row,
    index: i32,
) -> Result<ethereum_types::Signature, RollupStoreError> {
    let signature: [u8; 65] =
        read_from_row_blob(row, index)?
            .try_into()
            .map_err(|blob: Vec<u8>| {
                RollupStoreError::Custom(format!(
                    "stored signature has {} bytes instead of 65",
                    blob.len()
                ))
            })?;
    Ok(signature.into())
}

#[async_trait::async_trait]
impl StoreEngineRollup for SQLStore {
    async fn get_batch_number_by_block(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<u64>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * from blocks WHERE block_number = ?1",
                vec![block_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_int(&row, 1)?));
        }
        Ok(None)
    }

    /// Gets the L1 message hashes by a given batch number.
    async fn get_l1_out_message_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<H256>>, RollupStoreError> {
        let mut hashes = vec![];
        let mut rows = self
            .query(
                "SELECT * from l1_messages WHERE batch = ?1 ORDER BY idx ASC",
                vec![batch_number],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            hashes.push(read_from_row_h256(&row, 2)?);
        }
        if hashes.is_empty() {
            Ok(None)
        } else {
            Ok(Some(hashes))
        }
    }

    async fn get_balance_diffs_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BalanceDiff>>, RollupStoreError> {
        let mut balance_diffs = vec![];
        let mut rows = self
            .query(
                "SELECT * from balance_diffs WHERE batch = ?1 ORDER BY chain_id ASC",
                vec![batch_number],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let chain_id = U256::from_big_endian(read_from_row_h256(&row, 1)?.as_bytes());
            let value = U256::from_big_endian(read_from_row_h256(&row, 2)?.as_bytes());
            let message_hashes = read_from_row_blob(&row, 3)?
                .chunks(32)
                .map(h256_from_blob)
                .collect::<Result<Vec<_>, _>>()?;
            let value_per_token: Vec<AssetDiff> =
                bincode::deserialize(&read_from_row_blob(&row, 4)?).map_err(|e| {
                    RollupStoreError::Custom(format!(
                        "Failed to deserialize balance diff value_per_token: {e}"
                    ))
                })?;

            balance_diffs.push(BalanceDiff {
                chain_id,
                value,
                value_per_token,
                message_hashes,
            });
        }
        if balance_diffs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(balance_diffs))
        }
    }

    /// Returns the block numbers by a given batch_number
    async fn get_block_numbers_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BlockNumber>>, RollupStoreError> {
        let mut blocks = Vec::new();
        let mut rows = self
            .query(
                "SELECT * from blocks WHERE batch = ?1 ORDER BY block_number ASC",
                vec![batch_number],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let val = read_from_row_int(&row, 0)?;
            blocks.push(val);
        }
        if blocks.is_empty() {
            Ok(None)
        } else {
            Ok(Some(blocks))
        }
    }

    async fn get_l2_in_message_rolling_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<(u64, H256)>>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * FROM l2_rolling_hashes WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let vec = read_from_row_blob(&row, 1)?;
            let l2_rolling_hashes: Vec<(u64, H256)> = bincode::deserialize(&vec).map_err(|e| {
                RollupStoreError::Custom(format!("error deserializing l2 rolling hashes: {e}"))
            })?;
            return Ok(Some(l2_rolling_hashes));
        }
        Ok(None)
    }

    async fn get_l1_in_messages_rolling_hash_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * from privileged_transactions WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_h256(&row, 1)?));
        }
        Ok(None)
    }

    async fn get_non_privileged_transactions_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * from non_privileged_transactions WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let val = read_from_row_int(&row, 1)?;
            return Ok(Some(val));
        }
        Ok(None)
    }

    async fn get_state_root_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * FROM state_roots WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_h256(&row, 1)?));
        }
        Ok(None)
    }

    async fn get_last_block_hash_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT last_block_hash FROM last_block_hashes WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_h256(&row, 0)?));
        }
        Ok(None)
    }

    #[allow(unknown_lints, clippy::large_unopt_stack_frames)]
    async fn get_blob_bundle_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<Blob>>, RollupStoreError> {
        let mut bundles = Vec::new();
        let mut rows = self
            .query(
                "SELECT * FROM blob_bundles WHERE batch = ?1 ORDER BY idx ASC",
                vec![batch_number],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let val = read_from_row_blob(&row, 2)?;
            bundles.push(
                Blob::try_from(val).map_err(|_| {
                    RollupStoreError::Custom("error converting to Blob".to_string())
                })?,
            );
        }
        if bundles.is_empty() {
            Ok(None)
        } else {
            Ok(Some(bundles))
        }
    }

    async fn store_commit_tx_by_batch(
        &self,
        batch_number: u64,
        commit_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.store_commit_tx_by_batch_in_tx(batch_number, commit_tx, None)
            .await
    }

    async fn get_commit_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT commit_tx FROM commit_txs WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_h256(&row, 0)?));
        }
        Ok(None)
    }

    async fn store_verify_tx_by_batch(
        &self,
        batch_number: u64,
        verify_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.store_verify_tx_by_batch_in_tx(batch_number, verify_tx, None)
            .await
    }

    async fn get_verify_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT verify_tx FROM verify_txs WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            return Ok(Some(read_from_row_h256(&row, 0)?));
        }
        Ok(None)
    }

    async fn update_operations_count(
        &self,
        transaction_inc: u64,
        privileged_transactions_inc: u64,
        messages_inc: u64,
    ) -> Result<(), RollupStoreError> {
        self.execute(
            "UPDATE operation_count SET transactions = transactions + ?1, privileged_transactions = privileged_transactions + ?2, messages = messages + ?3",
            (transaction_inc, privileged_transactions_inc, messages_inc)).await?;
        Ok(())
    }

    async fn get_operations_count(&self) -> Result<[u64; 3], RollupStoreError> {
        let mut rows = self.query("SELECT * from operation_count", ()).await?;
        if let Some(row) = rows.next().await? {
            return Ok([
                read_from_row_int(&row, 1)?,
                read_from_row_int(&row, 2)?,
                read_from_row_int(&row, 3)?,
            ]);
        }
        Err(RollupStoreError::Custom(
            "missing operation_count row".to_string(),
        ))
    }

    /// Returns whether the batch with the given number is present.
    async fn contains_batch(&self, batch_number: &u64) -> Result<bool, RollupStoreError> {
        let mut row = self
            .query("SELECT * from blocks WHERE batch = ?1", vec![*batch_number])
            .await?;
        Ok(row.next().await?.is_some())
    }

    // NOTE: table is named `latest_sent` for backward compatibility with pre-refactor DBs.
    async fn get_latest_verified_batch_proof(&self) -> Result<(u64, u64), RollupStoreError> {
        let mut rows = self
            .query("SELECT batch, verified_at FROM latest_sent", ())
            .await?;
        if let Some(row) = rows.next().await? {
            let batch = read_from_row_int(&row, 0)?;
            let verified_at = read_from_row_int(&row, 1)?;
            return Ok((batch, verified_at));
        }
        Err(RollupStoreError::Custom(
            "missing latest_sent row".to_string(),
        ))
    }

    async fn set_latest_verified_batch_proof(
        &self,
        batch_number: u64,
        verified_at: u64,
    ) -> Result<(), RollupStoreError> {
        self.execute(
            "INSERT OR REPLACE INTO latest_sent (_id, batch, verified_at) VALUES (0, ?1, ?2)",
            (batch_number, verified_at),
        )
        .await?;
        Ok(())
    }

    async fn get_latest_sent_to_aligned(&self) -> Result<u64, RollupStoreError> {
        let mut rows = self
            .query("SELECT batch FROM latest_sent_to_aligned WHERE _id = 0", ())
            .await?;
        if let Some(row) = rows.next().await? {
            return read_from_row_int(&row, 0);
        }
        Err(RollupStoreError::Custom(
            "missing latest_sent_to_aligned row".to_string(),
        ))
    }

    async fn set_latest_sent_to_aligned(&self, batch_number: u64) -> Result<(), RollupStoreError> {
        // sent_at is vestigial (timeout uses verified_at from latest_sent); kept for schema compat.
        self.execute(
            "INSERT OR REPLACE INTO latest_sent_to_aligned (_id, batch, sent_at) VALUES (0, ?1, 0)",
            [batch_number],
        )
        .await?;
        Ok(())
    }

    async fn get_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Vec<AccountUpdate>>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT * FROM account_updates WHERE block_number = ?1",
                vec![block_number],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let vec = read_from_row_blob(&row, 1)?;
            return Ok(Some(bincode::deserialize(&vec)?));
        }
        Ok(None)
    }

    async fn store_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
        account_updates: Vec<AccountUpdate>,
    ) -> Result<(), RollupStoreError> {
        self.store_account_updates_by_block_number_in_tx(block_number, account_updates, None)
            .await
    }

    async fn delete_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.execute(
            "DELETE FROM account_updates WHERE block_number = ?1",
            [block_number],
        )
        .await
    }

    async fn revert_to_batch(&self, batch_number: u64) -> Result<(), RollupStoreError> {
        // No batch is stored with a number that doesn't fit in an integer of the database.
        let batch_number = batch_number.min(i64::MAX.unsigned_abs());
        let conn = self.write_conn.lock().await;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;
        self.delete_batches_in_tx(">", batch_number, Some(&transaction))
            .await?;
        // Only the blocks of the batches that are kept are left. A maximum without rows is NULL,
        // which no number is greater than.
        transaction
            .execute(
                "DELETE FROM account_updates
                 WHERE block_number > (SELECT COALESCE(MAX(block_number), 0) FROM blocks)",
                (),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn store_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        seal_generation: u64,
        prover_type: ProverType,
        proof: ProverOutput,
    ) -> Result<bool, RollupStoreError> {
        let serialized_proof = bincode::serialize(&proof)?;
        let prover_type: u32 = prover_type.into();
        let conn = self.write_conn.lock().await;
        // The check and the write are the same statement, so no batch is sealed in between.
        let rows = conn
            .execute(
                &format!(
                    "INSERT OR REPLACE INTO batch_proofs
                     SELECT ?1, ?3, ?4 FROM state_roots WHERE {IS_SEALED}"
                ),
                (batch_number, seal_generation, prover_type, serialized_proof),
            )
            .await?;
        Ok(rows > 0)
    }

    async fn get_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        prover_type: ProverType,
    ) -> Result<Option<ProverOutput>, RollupStoreError> {
        let prover_type: u32 = prover_type.into();
        let mut rows = self
            .query(
                "SELECT proof from batch_proofs WHERE batch = ?1 AND prover_type = ?2",
                (batch_number, prover_type),
            )
            .await?;

        if let Some(row) = rows.next().await? {
            let vec = read_from_row_blob(&row, 0)?;
            return Ok(Some(bincode::deserialize(&vec)?));
        }
        Ok(None)
    }

    async fn snapshot_of_batch(
        &self,
        _batch_number: u64,
    ) -> Result<Arc<dyn StoreEngineRollup>, RollupStoreError> {
        let read_conn = self.database.connect()?;
        // It never ends, so all that this connection reads is from the moment of its first read.
        read_conn.execute("BEGIN DEFERRED", ()).await?;
        Ok(Arc::new(self.reading_from(read_conn)))
    }

    async fn seal_genesis_batch(&self, genesis: Batch) -> Result<(), RollupStoreError> {
        let conn = self.write_conn.lock().await;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        let stored = self.reading_from(Connection::clone(&transaction));
        if stored.has_genesis_batch().await? {
            return Ok(());
        }
        for table in BATCH_TABLES {
            if has_rows(&transaction, &format!("SELECT 1 FROM {table} LIMIT 1")).await? {
                return Err(RollupStoreError::MissingGenesisBatch);
            }
        }
        self.seal_batch_in_tx(genesis, &transaction).await?;

        transaction.commit().await.map_err(RollupStoreError::from)
    }

    async fn get_seal_generation(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT COALESCE(generation, 0) FROM state_roots
                 LEFT JOIN seal_generations USING (batch) WHERE batch = ?1",
                [batch_number],
            )
            .await?;
        rows.next()
            .await?
            .map(|row| read_from_row_int(&row, 0))
            .transpose()
    }

    async fn seal_batch(&self, batch: Batch) -> Result<(), RollupStoreError> {
        let conn = self.write_conn.lock().await;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        self.seal_batch_in_tx(batch, &transaction).await?;

        transaction.commit().await.map_err(RollupStoreError::from)
    }

    async fn seal_batch_with_prover_input(
        &self,
        batch: Batch,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        let conn = self.write_conn.lock().await;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        // In this order: sealing the batch deletes the prover inputs of its number.
        let batch_number = batch.number;
        self.seal_batch_in_tx(batch, &transaction).await?;

        self.store_prover_input_by_batch_and_version_in_tx(
            batch_number,
            prover_version,
            prover_input,
            Some(&transaction),
        )
        .await?;

        transaction.commit().await.map_err(RollupStoreError::from)
    }

    async fn seal_next_batch(
        &self,
        batch: Batch,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        let conn = self.write_conn.lock().await;
        // Takes the write lock now, so what the check reads can't change before the commit.
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        if !is_next_batch(&transaction, &batch).await? {
            transaction.rollback().await?;
            return Ok(false);
        }
        // In this order: sealing the batch deletes the signature of its number.
        let batch_number = batch.number;
        self.seal_batch_in_tx(batch, &transaction).await?;
        transaction
            .execute(
                "INSERT INTO batch_signatures VALUES (?1, ?2)",
                (batch_number, Vec::from(signature.to_fixed_bytes())),
            )
            .await?;

        transaction.commit().await?;
        Ok(true)
    }

    async fn store_signature_by_block(
        &self,
        block_hash: H256,
        signature: ethereum_types::Signature,
    ) -> Result<(), RollupStoreError> {
        self.execute_in_tx(
            vec![
                (
                    "DELETE FROM block_signatures WHERE block_hash = ?1",
                    vec![Vec::from(block_hash.to_fixed_bytes())].into_params()?,
                ),
                (
                    "INSERT INTO block_signatures VALUES (?1, ?2)",
                    (
                        Vec::from(block_hash.to_fixed_bytes()),
                        Vec::from(signature.as_fixed_bytes()),
                    )
                        .into_params()?,
                ),
            ],
            None,
        )
        .await
    }

    async fn get_signature_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT signature FROM block_signatures WHERE block_hash = ?1",
                vec![Vec::from(block_hash.to_fixed_bytes())],
            )
            .await?;
        rows.next()
            .await?
            .map(|row| read_from_row_signature(&row, 0))
            .transpose()
    }

    async fn store_signature_by_batch(
        &self,
        batch_number: u64,
        seal_generation: u64,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        let conn = self.write_conn.lock().await;
        // The check and the write are the same statement, so no batch is sealed in between.
        let rows = conn
            .execute(
                &format!(
                    "INSERT OR REPLACE INTO batch_signatures
                     SELECT ?1, ?3 FROM state_roots WHERE {IS_SEALED}"
                ),
                (
                    batch_number,
                    seal_generation,
                    Vec::from(signature.to_fixed_bytes()),
                ),
            )
            .await?;
        Ok(rows > 0)
    }

    async fn get_signature_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT signature FROM batch_signatures WHERE batch = ?1",
                vec![batch_number],
            )
            .await?;
        rows.next()
            .await?
            .map(|row| read_from_row_signature(&row, 0))
            .transpose()
    }

    async fn delete_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<(), RollupStoreError> {
        let prover_type: u32 = proof_type.into();
        self.execute_in_tx(
            vec![(
                "DELETE FROM batch_proofs WHERE batch = ?1 AND prover_type = ?2",
                (batch_number, prover_type).into_params()?,
            )],
            None,
        )
        .await
    }

    async fn get_last_batch_number(&self) -> Result<Option<u64>, RollupStoreError> {
        let mut rows = self.query("SELECT MAX(batch) FROM state_roots", ()).await?;
        rows.next()
            .await?
            .map(|row| read_from_row_int(&row, 0))
            .transpose()
    }

    async fn store_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        self.store_prover_input_by_batch_and_version_in_tx(
            batch_number,
            prover_version,
            prover_input,
            None,
        )
        .await
    }

    async fn contains_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<bool, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT 1 FROM batch_prover_input WHERE batch = ?1 AND prover_version = ?2",
                (batch_number, prover_version),
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    async fn get_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<Option<ProverInputData>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT prover_input FROM batch_prover_input WHERE batch = ?1 AND prover_version = ?2",
                (batch_number, prover_version),
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let vec = read_from_row_blob(&row, 0)?;

            let prover_input = prover_input::decode(&vec).map_err(|e| {
                RollupStoreError::Custom(format!(
                    "Failed to deserialize prover input for batch {batch_number} and version {prover_version}: {e}",
                ))
            })?;

            return Ok(Some(prover_input));
        }
        Ok(None)
    }

    async fn store_fee_config_by_block(
        &self,
        block_hash: H256,
        fee_config: FeeConfig,
    ) -> Result<(), RollupStoreError> {
        let serialized = bincode::serialize(&fee_config)?;
        self.execute(
            "INSERT OR REPLACE INTO fee_configs_by_hash VALUES (?1, ?2)",
            (Vec::from(block_hash.to_fixed_bytes()), serialized),
        )
        .await
    }

    async fn get_fee_config_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<FeeConfig>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT fee_config FROM fee_configs_by_hash WHERE block_hash = ?1",
                vec![Vec::from(block_hash.to_fixed_bytes())],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let vec = read_from_row_blob(&row, 0)?;
            return Ok(Some(bincode::deserialize(&vec)?));
        }
        Ok(None)
    }

    async fn store_execute_input(
        &self,
        block_number: BlockNumber,
        block_hash: H256,
        input: Vec<u8>,
    ) -> Result<(), RollupStoreError> {
        self.execute(
            "INSERT OR REPLACE INTO execute_inputs VALUES (?1, ?2, ?3)",
            (Vec::from(block_hash.to_fixed_bytes()), block_number, input),
        )
        .await
    }

    async fn get_execute_input(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<u8>>, RollupStoreError> {
        let mut rows = self
            .query(
                "SELECT input FROM execute_inputs WHERE block_hash = ?1",
                vec![Vec::from(block_hash.to_fixed_bytes())],
            )
            .await?;
        rows.next()
            .await?
            .map(|row| read_from_row_blob(&row, 0))
            .transpose()
    }

    async fn remove_execute_input(&self, block_hash: H256) -> Result<(), RollupStoreError> {
        self.execute(
            "DELETE FROM execute_inputs WHERE block_hash = ?1",
            vec![Vec::from(block_hash.to_fixed_bytes())],
        )
        .await
    }

    async fn prune_execute_inputs(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.execute(
            "DELETE FROM execute_inputs WHERE block_number <= ?1",
            vec![block_number],
        )
        .await
    }

    async fn move_fee_configs_by_number(
        &self,
        canonical_hash: &CanonicalHash<'_>,
    ) -> Result<u64, RollupStoreError> {
        let conn = self.write_conn.lock().await;
        let mut moved = 0;
        // Each transaction leaves the ones that it moved or removed out of the next, also if the node
        // stops in between.
        loop {
            let transaction = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await?;
            let mut rows = transaction
                .query(
                    "SELECT block_number, fee_config FROM fee_config ORDER BY block_number LIMIT 10000",
                    (),
                )
                .await?;
            let mut fee_configs = Vec::new();
            while let Some(row) = rows.next().await? {
                fee_configs.push((read_from_row_int(&row, 0)?, read_from_row_blob(&row, 1)?));
            }
            drop(rows);
            let Some(last_block) = fee_configs.last().map(|(number, _)| *number) else {
                return Ok(moved);
            };
            for (block_number, fee_config) in fee_configs {
                let Some(block_hash) = canonical_hash(block_number)? else {
                    continue;
                };
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO fee_configs_by_hash VALUES (?1, ?2)",
                        (Vec::from(block_hash.to_fixed_bytes()), fee_config),
                    )
                    .await?;
                moved += 1;
            }
            transaction
                .execute(
                    "DELETE FROM fee_config WHERE block_number <= ?1",
                    [last_block],
                )
                .await?;
            transaction.commit().await?;
        }
    }
}

async fn has_rows(transaction: &Transaction, query: &str) -> Result<bool, RollupStoreError> {
    let mut rows = transaction.query(query, ()).await?;
    Ok(rows.next().await?.is_some())
}

/// Whether `batch` has blocks, and it and its first block come right after the last sealed batch.
async fn is_next_batch(transaction: &Transaction, batch: &Batch) -> Result<bool, RollupStoreError> {
    let Some(last_batch) = read_max(transaction, "SELECT MAX(batch) FROM state_roots", ()).await?
    else {
        return Ok(false);
    };
    let last_block = read_max(
        transaction,
        "SELECT MAX(block_number) FROM blocks WHERE batch = ?1",
        [last_batch],
    )
    .await?;
    Ok(last_batch.checked_add(1) == Some(batch.number)
        && last_block.and_then(|block| block.checked_add(1)) == Some(batch.first_block)
        && batch.first_block <= batch.last_block)
}

/// Runs a query that selects a `MAX`, which is null if there are no rows.
async fn read_max(
    transaction: &Transaction,
    sql: &str,
    params: impl IntoParams,
) -> Result<Option<u64>, RollupStoreError> {
    let Some(row) = transaction.query(sql, params).await?.next().await? else {
        return Ok(None);
    };
    match row.get_value(0)? {
        Value::Null => Ok(None),
        _ => read_from_row_int(&row, 0).map(Some),
    }
}
