use std::{path::Path, sync::Arc};

use crate::api::StoreEngineRollup;
use crate::error::RollupStoreError;
use crate::store_db::in_memory::Store as InMemoryStore;
#[cfg(feature = "sql")]
use crate::store_db::sql::SQLStore;
use ethrex_common::{
    H256,
    types::{
        AccountUpdate, Blob, BlobsBundle, BlockNumber, Fork, balance_diff::BalanceDiff,
        batch::Batch, fee_config::FeeConfig,
    },
};
use ethrex_l2_common::prover::{ProverInputData, ProverOutput, ProverType};
use tracing::info;

#[derive(Debug, Clone)]
pub struct Store {
    engine: Arc<dyn StoreEngineRollup>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            engine: Arc::new(InMemoryStore::new()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineType {
    InMemory,
    #[cfg(feature = "sql")]
    SQL,
}

impl Store {
    pub fn new(_path: &Path, engine_type: EngineType) -> Result<Self, RollupStoreError> {
        info!("Starting l2 storage engine ({engine_type:?})");
        let store = match engine_type {
            EngineType::InMemory => Self {
                engine: Arc::new(InMemoryStore::new()),
            },
            #[cfg(feature = "sql")]
            EngineType::SQL => Self {
                engine: Arc::new(SQLStore::new(_path)?),
            },
        };
        info!("Started l2 store engine");
        Ok(store)
    }

    pub async fn init(&self) -> Result<(), RollupStoreError> {
        // Stores batch 0 with block 0, only in a new store: it would replace the ones after it.
        self.engine
            .seal_genesis_batch(Batch {
                number: 0,
                first_block: 0,
                last_block: 0,
                last_block_hash: None,
                state_root: H256::zero(),
                l1_in_messages_rolling_hash: H256::zero(),
                l2_in_message_rolling_hashes: Vec::new(),
                l1_out_message_hashes: Vec::new(),
                non_privileged_transactions: 0,
                balance_diffs: Vec::new(),
                blobs_bundle: BlobsBundle::empty(),
                commit_tx: None,
                verify_tx: None,
            })
            .await?;
        // An error here is better than one each time that something reads the batch.
        if let Some((genesis, _, _)) = self.get_batch_with_signature(0, Fork::Osaka).await?
            && (genesis.first_block, genesis.last_block) != (0, 0)
        {
            return Err(RollupStoreError::InvalidGenesisBatch(
                genesis.first_block,
                genesis.last_block,
            ));
        }
        // Sets the latest verified batch proof to 0
        if self.get_latest_verified_batch_proof().await.is_err() {
            self.set_latest_verified_batch_proof(0, 0).await?;
        };
        // Initialize the aligned cursor if not set
        if self.get_latest_sent_to_aligned().await.is_err() {
            self.set_latest_sent_to_aligned(0).await?;
        };
        Ok(())
    }

    /// Returns the block numbers by a given batch_number
    pub async fn get_block_numbers_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BlockNumber>>, RollupStoreError> {
        self.engine.get_block_numbers_by_batch(batch_number).await
    }

    pub async fn get_batch_number_by_block(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<u64>, RollupStoreError> {
        self.engine.get_batch_number_by_block(block_number).await
    }

    pub async fn get_l1_out_message_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<H256>>, RollupStoreError> {
        self.engine
            .get_l1_out_message_hashes_by_batch(batch_number)
            .await
    }

    pub async fn get_balance_diffs_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BalanceDiff>>, RollupStoreError> {
        self.engine.get_balance_diffs_by_batch(batch_number).await
    }

    pub async fn get_l1_in_messages_rolling_hash_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        self.engine
            .get_l1_in_messages_rolling_hash_by_batch_number(batch_number)
            .await
    }

    pub async fn get_l2_in_message_rolling_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<(u64, H256)>>, RollupStoreError> {
        self.engine
            .get_l2_in_message_rolling_hashes_by_batch(batch_number)
            .await
    }

    pub async fn get_state_root_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        self.engine
            .get_state_root_by_batch_number(batch_number)
            .await
    }

    /// Returns the hash of the last block of a batch, as it was when the batch was sealed.
    /// `None` if the batch isn't sealed, or was sealed without it.
    pub async fn get_last_block_hash_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        self.engine.get_last_block_hash_by_batch(batch_number).await
    }

    pub async fn get_blobs_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<Blob>>, RollupStoreError> {
        self.engine
            .get_blob_bundle_by_batch_number(batch_number)
            .await
    }

    pub async fn get_commit_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        self.engine.get_commit_tx_by_batch(batch_number).await
    }

    pub async fn store_commit_tx_by_batch(
        &self,
        batch_number: u64,
        commit_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_commit_tx_by_batch(batch_number, commit_tx)
            .await
    }

    pub async fn get_verify_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        self.engine.get_verify_tx_by_batch(batch_number).await
    }

    pub async fn store_verify_tx_by_batch(
        &self,
        batch_number: u64,
        verify_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_verify_tx_by_batch(batch_number, verify_tx)
            .await
    }

    pub async fn get_batch_number(&self) -> Result<Option<u64>, RollupStoreError> {
        self.engine.get_last_batch_number().await
    }

    pub async fn get_batch(
        &self,
        batch_number: u64,
        fork: Fork,
    ) -> Result<Option<Batch>, RollupStoreError> {
        let Some(blocks) = self.get_block_numbers_by_batch(batch_number).await? else {
            return Ok(None);
        };

        let first_block = *blocks.first().ok_or(RollupStoreError::Custom(
            "Failed while trying to retrieve the first block of a known batch. This is a bug."
                .to_owned(),
        ))?;
        let last_block = *blocks.last().ok_or(RollupStoreError::Custom(
            "Failed while trying to retrieve the last block of a known batch. This is a bug."
                .to_owned(),
        ))?;

        let state_root =
            self.get_state_root_by_batch(batch_number)
                .await?
                .ok_or(RollupStoreError::Custom(
                "Failed while trying to retrieve the state root of a known batch. This is a bug."
                    .to_owned(),
            ))?;

        let last_block_hash = self.get_last_block_hash_by_batch(batch_number).await?;

        let blobs_bundle = BlobsBundle::create_from_blobs(
            // Currently validium mode doesn't generate blobs, so no one will be stored
            // TODO: If/When that behaviour change, this should throw error on None
            &self
                .get_blobs_by_batch(batch_number)
                .await?
                .unwrap_or_default(),
                if fork <= Fork::Prague { None } else { Some(1) },
        ).map_err(|e| {
            RollupStoreError::Custom(format!("Failed to create blobs bundle from blob while getting batch from database: {e}. This is a bug"))
        })?;

        let l1_out_message_hashes = self
            .get_l1_out_message_hashes_by_batch(batch_number)
            .await?
            .unwrap_or_default();

        let balance_diffs = self
            .get_balance_diffs_by_batch(batch_number)
            .await?
            .unwrap_or_default();

        let l1_in_messages_rolling_hash = self
            .get_l1_in_messages_rolling_hash_by_batch_number(batch_number)
            .await?.ok_or(RollupStoreError::Custom(
            "Failed while trying to retrieve the deposit logs hash of a known batch. This is a bug."
                .to_owned(),
        ))?;

        let non_privileged_transactions = self
            .engine
            .get_non_privileged_transactions_by_batch(batch_number)
            .await?
            .ok_or(RollupStoreError::Custom(
            "Failed while trying to retrieve the non-privileged transactions count of a known batch. This is a bug."
                .to_owned(),
        ))?;

        let l2_in_message_rolling_hashes = self
            .get_l2_in_message_rolling_hashes_by_batch(batch_number)
            .await?
            .ok_or(RollupStoreError::Custom(
            "Failed while trying to retrieve the L2 in messages rolling hashes of a known batch. This is a bug."
                .to_owned(),
        ))?;

        let commit_tx = self.get_commit_tx_by_batch(batch_number).await?;

        let verify_tx = self.get_verify_tx_by_batch(batch_number).await?;

        Ok(Some(Batch {
            number: batch_number,
            first_block,
            last_block,
            last_block_hash,
            state_root,
            blobs_bundle,
            l1_out_message_hashes,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            non_privileged_transactions,
            balance_diffs,
            commit_tx,
            verify_tx,
        }))
    }

    /// Returns a batch, its generation and the sequencer's signature of it, if it is stored. They are
    /// read at once, so they are of this batch even if another one is replacing it.
    ///
    /// See [`Self::get_seal_generation`]. [`Self::store_signature_by_batch`] needs it.
    pub async fn get_batch_with_signature(
        &self,
        batch_number: u64,
        fork: Fork,
    ) -> Result<Option<(Batch, u64, Option<ethereum_types::Signature>)>, RollupStoreError> {
        let snapshot = Self {
            engine: self.engine.snapshot_of_batch(batch_number).await?,
        };
        let Some(batch) = snapshot.get_batch(batch_number, fork).await? else {
            return Ok(None);
        };
        let Some(seal_generation) = snapshot.get_seal_generation(batch_number).await? else {
            return Ok(None);
        };
        let signature = snapshot.get_signature_by_batch(batch_number).await?;
        Ok(Some((batch, seal_generation, signature)))
    }

    /// Returns the generation of the batch that is sealed with this number, or `None` if there isn't
    /// any.
    ///
    /// Signing and proving a batch take time, and another one can be sealed in place of it
    /// meanwhile. Each batch sealed with a number has a higher generation than the ones before, even
    /// if both only differ in something as small as an L1 message, so what was made for one is never
    /// stored for another. The first one is random, for the batches of a store that was lost not to be
    /// taken for the ones of the next. It is 0 if the batch was sealed by a version that didn't store
    /// it.
    pub async fn get_seal_generation(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError> {
        self.engine.get_seal_generation(batch_number).await
    }

    /// Seals a batch, in place of the one with its number if there is one.
    ///
    /// Everything stored for the replaced one is removed in the same atomic operation: its proofs,
    /// prover inputs, L1 transactions and signature aren't of the new one. The batches after it
    /// start where it ended, so they are removed too.
    pub async fn seal_batch(&self, batch: Batch) -> Result<(), RollupStoreError> {
        self.engine.seal_batch(batch).await
    }

    /// Seals a batch along with its prover input data in one atomic operation.
    pub async fn seal_batch_with_prover_input(
        &self,
        batch: Batch,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .seal_batch_with_prover_input(batch, prover_version, prover_input)
            .await
    }

    /// Seals a batch received from a peer, as [`Self::seal_batch`] does, along with the sequencer's
    /// signature of it, in one atomic operation: peers don't get a sealed batch again, so a
    /// signature lost in between could not be recovered.
    ///
    /// Returns `false`, leaving every batch, signature and prover input as they are, if the batch
    /// has no blocks, or it and its first block don't come right after the last sealed batch. The
    /// check is part of the operation, so it holds even if another batch is being sealed at the
    /// same time, by this node or from L1.
    pub async fn seal_next_batch(
        &self,
        batch: Batch,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        self.engine.seal_next_batch(batch, signature).await
    }

    pub async fn update_operations_count(
        &self,
        transaction_inc: u64,
        privileged_tx_inc: u64,
        messages_inc: u64,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .update_operations_count(transaction_inc, privileged_tx_inc, messages_inc)
            .await
    }

    pub async fn get_operations_count(&self) -> Result<[u64; 3], RollupStoreError> {
        self.engine.get_operations_count().await
    }

    /// Returns whether the batch with the given number is present.
    pub async fn contains_batch(&self, batch_number: &u64) -> Result<bool, RollupStoreError> {
        self.engine.contains_batch(batch_number).await
    }

    /// Stores the sequencer signature for a given block hash.
    /// When the lead sequencer sends a block by P2P, it signs the message and it is validated
    /// If we want to gossip or broadcast the message, we need to store the signature for later use
    pub async fn store_signature_by_block(
        &self,
        block_hash: H256,
        signature: ethereum_types::Signature,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_signature_by_block(block_hash, signature)
            .await
    }

    /// Returns the sequencer signature for a given block hash.
    /// We want to retrieve the validated signature to broadcast or gossip the block to the peers
    /// So they can also validate the message
    pub async fn get_signature_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        self.engine.get_signature_by_block(block_hash).await
    }

    /// Stores the sequencer signature of a batch.
    /// When the lead sequencer sends a batch by P2P, it
    /// should also sign it, this will map a batch number
    /// to the batch's signature.
    ///
    /// Returns `false`, without storing it, if the batch that is sealed with this number has another
    /// generation: it replaced the one that was signed since it was read.
    pub async fn store_signature_by_batch(
        &self,
        batch_number: u64,
        seal_generation: u64,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        self.engine
            .store_signature_by_batch(batch_number, seal_generation, signature)
            .await
    }

    /// Returns the sequencer signature for a given batch number.
    /// This is used mostly in P2P to avoid signing an
    /// already known batch.
    pub async fn get_signature_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        self.engine.get_signature_by_batch(batch_number).await
    }

    /// Returns `(batch_number, verified_at_secs)` for the latest batch verified on-chain.
    pub async fn get_latest_verified_batch_proof(&self) -> Result<(u64, u64), RollupStoreError> {
        self.engine.get_latest_verified_batch_proof().await
    }

    /// Records that `batch_number` was verified on-chain at `verified_at` (unix secs).
    pub async fn set_latest_verified_batch_proof(
        &self,
        batch_number: u64,
        verified_at: u64,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .set_latest_verified_batch_proof(batch_number, verified_at)
            .await
    }

    /// Returns the batch number for the latest proof sent to the Aligned gateway.
    pub async fn get_latest_sent_to_aligned(&self) -> Result<u64, RollupStoreError> {
        self.engine.get_latest_sent_to_aligned().await
    }

    /// Records that `batch_number` was sent to the Aligned gateway.
    pub async fn set_latest_sent_to_aligned(
        &self,
        batch_number: u64,
    ) -> Result<(), RollupStoreError> {
        self.engine.set_latest_sent_to_aligned(batch_number).await
    }

    /// Returns the account updates yielded from executing a block
    pub async fn get_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Vec<AccountUpdate>>, RollupStoreError> {
        self.engine
            .get_account_updates_by_block_number(block_number)
            .await
    }

    /// Stores the account updates yielded from executing a block
    pub async fn store_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
        account_updates: Vec<AccountUpdate>,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_account_updates_by_block_number(block_number, account_updates)
            .await
    }

    pub async fn delete_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .delete_account_updates_by_block_number(block_number)
            .await
    }

    /// Stores a proof of a batch.
    ///
    /// Returns `false`, without storing it, if the batch that is sealed with this number has another
    /// generation: it replaced the one that was proven, and with this proof there nobody would prove
    /// the new one.
    pub async fn store_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        seal_generation: u64,
        proof_type: ProverType,
        proof: ProverOutput,
    ) -> Result<bool, RollupStoreError> {
        self.engine
            .store_proof_by_batch_and_type(batch_number, seal_generation, proof_type, proof)
            .await
    }

    pub async fn get_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<Option<ProverOutput>, RollupStoreError> {
        self.engine
            .get_proof_by_batch_and_type(batch_number, proof_type)
            .await
    }

    /// Reverts to a previous batch, discarding operations in them
    pub async fn revert_to_batch(&self, batch_number: u64) -> Result<(), RollupStoreError> {
        self.engine.revert_to_batch(batch_number).await
    }

    pub async fn delete_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .delete_proof_by_batch_and_type(batch_number, proof_type)
            .await
    }

    pub async fn store_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_prover_input_by_batch_and_version(batch_number, prover_version, prover_input)
            .await
    }

    /// Whether an input for `batch_number` was stored by `prover_version`, without decoding it.
    pub async fn contains_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<bool, RollupStoreError> {
        self.engine
            .contains_prover_input_by_batch_and_version(batch_number, prover_version)
            .await
    }

    pub async fn get_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<Option<ProverInputData>, RollupStoreError> {
        self.engine
            .get_prover_input_by_batch_and_version(batch_number, prover_version)
            .await
    }

    /// Stores the fee config that a block was produced with.
    ///
    /// It is stored before the block is canonical, and the block may never be, so it doesn't change
    /// the one of any other block with the same number.
    pub async fn store_fee_config_by_block(
        &self,
        block_hash: H256,
        fee_config: FeeConfig,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_fee_config_by_block(block_hash, fee_config)
            .await
    }

    /// Returns the fee config that a block was produced with.
    pub async fn get_fee_config_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<FeeConfig>, RollupStoreError> {
        self.engine.get_fee_config_by_block(block_hash).await
    }

    /// Stores by hash the fee configs that an older version stored by block number, and returns how
    /// many there were. Until then, the blocks of that version have none.
    ///
    /// They are the ones of the canonical blocks, whose hashes `canonical_hash` returns. This has to
    /// be done before any of those blocks can be replaced: the new one would get the fee config of the
    /// other, and it would be sent to peers as its own. The ones without a canonical block are removed
    /// for the same reason.
    pub async fn move_fee_configs_by_number(
        &self,
        canonical_hash: impl Fn(BlockNumber) -> Result<Option<H256>, RollupStoreError> + Send + Sync,
    ) -> Result<u64, RollupStoreError> {
        self.engine
            .move_fee_configs_by_number(&canonical_hash)
            .await
    }

    /// Stores the EXECUTE precompile input that settles a native rollup block, by the hash of
    /// the block.
    pub async fn store_execute_input(
        &self,
        block_number: BlockNumber,
        block_hash: H256,
        input: Vec<u8>,
    ) -> Result<(), RollupStoreError> {
        self.engine
            .store_execute_input(block_number, block_hash, input)
            .await
    }

    /// Returns the EXECUTE precompile input of a native rollup block.
    pub async fn get_execute_input(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<u8>>, RollupStoreError> {
        self.engine.get_execute_input(block_hash).await
    }

    /// Removes the EXECUTE precompile input of a native rollup block.
    pub async fn remove_execute_input(&self, block_hash: H256) -> Result<(), RollupStoreError> {
        self.engine.remove_execute_input(block_hash).await
    }

    /// Removes the EXECUTE precompile inputs of the blocks up to `block_number`, included.
    pub async fn prune_execute_inputs(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.engine.prune_execute_inputs(block_number).await
    }
}
