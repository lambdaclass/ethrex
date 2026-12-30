// Storage API for L2

use std::{fmt::Debug, sync::Arc};

use ethrex_common::{
    H256,
    types::{
        AccountUpdate, Blob, BlockNumber, balance_diff::BalanceDiff, batch::Batch,
        fee_config::FeeConfig,
    },
};
use ethrex_l2_common::prover::{ProverInputData, ProverOutput, ProverType};

use crate::error::RollupStoreError;

/// Returns the hash of the canonical block with a number.
pub type CanonicalHash<'a> =
    dyn Fn(BlockNumber) -> Result<Option<H256>, RollupStoreError> + Send + Sync + 'a;

// We need async_trait because the stabilized feature lacks support for object safety
// (i.e. dyn StoreEngine)
#[async_trait::async_trait]
pub trait StoreEngineRollup: Debug + Send + Sync {
    /// Returns the batch number by a given block number.
    async fn get_batch_number_by_block(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<u64>, RollupStoreError>;

    /// Gets the L1 message hashes by a given batch number.
    async fn get_l1_out_message_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<H256>>, RollupStoreError>;

    /// Returns the block numbers by a given batch_number
    async fn get_block_numbers_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BlockNumber>>, RollupStoreError>;

    /// Returns the balance diffs by a given batch_number
    async fn get_balance_diffs_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BalanceDiff>>, RollupStoreError>;

    async fn get_l1_in_messages_rolling_hash_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError>;

    async fn get_l2_in_message_rolling_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<(u64, H256)>>, RollupStoreError>;

    async fn get_non_privileged_transactions_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError>;

    async fn get_state_root_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError>;

    async fn get_last_block_hash_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError>;

    async fn get_blob_bundle_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<Blob>>, RollupStoreError>;

    async fn get_commit_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError>;

    async fn store_commit_tx_by_batch(
        &self,
        batch_number: u64,
        commit_tx: H256,
    ) -> Result<(), RollupStoreError>;

    /// Returns a store to read a batch, its generation and its signature from, all as they are now,
    /// even if the batch is replaced in between. It isn't for anything else.
    async fn snapshot_of_batch(
        &self,
        batch_number: u64,
    ) -> Result<Arc<dyn StoreEngineRollup>, RollupStoreError>;

    /// Seals `genesis`, the batch 0, if nothing is stored for any batch. If it is sealed already,
    /// and everything that reading it needs is there, does nothing. Otherwise returns an error,
    /// without changing anything.
    async fn seal_genesis_batch(&self, genesis: Batch) -> Result<(), RollupStoreError>;

    /// Returns the generation of the batch that is sealed with this number, or `None` if there
    /// isn't any. Each batch sealed with a number has a higher one than all those sealed with it
    /// before, also if they were removed in between, so it tells the batch from the ones it
    /// replaced. It is 0 if the batch was sealed by a version that didn't store it.
    async fn get_seal_generation(&self, batch_number: u64)
    -> Result<Option<u64>, RollupStoreError>;

    /// Seals `batch`, after removing everything that is stored for its number and the later ones.
    async fn seal_batch(&self, batch: Batch) -> Result<(), RollupStoreError>;

    async fn seal_batch_with_prover_input(
        &self,
        batch: Batch,
        prover_version: &str,
        prover_input_data: ProverInputData,
    ) -> Result<(), RollupStoreError>;

    /// Seals `batch` as [`Self::seal_batch`] does, along with the sequencer's signature of it, or
    /// stores neither. Returns `false`, without storing or deleting anything, if it has no blocks or
    /// doesn't follow the last sealed batch.
    async fn seal_next_batch(
        &self,
        batch: Batch,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError>;

    async fn get_last_batch_number(&self) -> Result<Option<u64>, RollupStoreError>;

    async fn get_verify_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError>;

    async fn store_verify_tx_by_batch(
        &self,
        batch_number: u64,
        verify_tx: H256,
    ) -> Result<(), RollupStoreError>;

    async fn update_operations_count(
        &self,
        transaction_inc: u64,
        privileged_tx_inc: u64,
        messages_inc: u64,
    ) -> Result<(), RollupStoreError>;

    async fn get_operations_count(&self) -> Result<[u64; 3], RollupStoreError>;

    /// Returns whether the batch with the given number is present.
    async fn contains_batch(&self, batch_number: &u64) -> Result<bool, RollupStoreError>;

    /// Stores the sequencer signature for a given block hash.
    async fn store_signature_by_block(
        &self,
        block_hash: H256,
        signature: ethereum_types::Signature,
    ) -> Result<(), RollupStoreError>;

    /// Retrieves the sequencer signature for a given block hash.
    async fn get_signature_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError>;

    /// Stores the sequencer signature of a batch. Returns `false`, without storing it, if the one
    /// that is sealed with its number has another generation, or there is none.
    async fn store_signature_by_batch(
        &self,
        batch_number: u64,
        seal_generation: u64,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError>;

    /// Retrieves the sequencer signature for a given batch number.
    async fn get_signature_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError>;

    /// Returns `(batch_number, verified_at_secs)` for the latest batch verified on-chain.
    async fn get_latest_verified_batch_proof(&self) -> Result<(u64, u64), RollupStoreError>;

    /// Records that `batch_number` was verified on-chain at `verified_at` (unix secs).
    async fn set_latest_verified_batch_proof(
        &self,
        batch_number: u64,
        verified_at: u64,
    ) -> Result<(), RollupStoreError>;

    /// Returns the batch number for the latest proof sent to the Aligned gateway.
    async fn get_latest_sent_to_aligned(&self) -> Result<u64, RollupStoreError>;

    /// Records that `batch_number` was sent to the Aligned gateway.
    async fn set_latest_sent_to_aligned(&self, batch_number: u64) -> Result<(), RollupStoreError>;

    async fn get_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Vec<AccountUpdate>>, RollupStoreError>;

    async fn store_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
        account_updates: Vec<AccountUpdate>,
    ) -> Result<(), RollupStoreError>;

    async fn delete_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError>;

    /// Stores a proof of a batch. Returns `false`, without storing it, if the one that is sealed with
    /// its number has another generation, or there is none.
    async fn store_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        seal_generation: u64,
        proof_type: ProverType,
        proof: ProverOutput,
    ) -> Result<bool, RollupStoreError>;

    async fn get_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<Option<ProverOutput>, RollupStoreError>;

    async fn delete_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<(), RollupStoreError>;

    /// Removes every batch after `batch_number`, and everything stored for them. The account updates
    /// of all the blocks after the last one that is kept are removed too, also if no batch has them:
    /// they are stored by the number of the block, and another one can take its place.
    async fn revert_to_batch(&self, batch_number: u64) -> Result<(), RollupStoreError>;

    async fn store_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError>;

    /// Whether an input for `batch_number` was stored by `prover_version`, without decoding it.
    async fn contains_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<bool, RollupStoreError>;

    async fn get_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<Option<ProverInputData>, RollupStoreError>;

    /// Stores the fee config that a block was produced with.
    async fn store_fee_config_by_block(
        &self,
        block_hash: H256,
        fee_config: FeeConfig,
    ) -> Result<(), RollupStoreError>;

    /// Returns the fee config that a block was produced with.
    async fn get_fee_config_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<FeeConfig>, RollupStoreError>;

    /// Stores the EXECUTE precompile input that settles a native rollup block.
    async fn store_execute_input(
        &self,
        block_number: BlockNumber,
        block_hash: H256,
        input: Vec<u8>,
    ) -> Result<(), RollupStoreError>;

    /// Returns the EXECUTE precompile input of a native rollup block.
    async fn get_execute_input(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<u8>>, RollupStoreError>;

    /// Removes the EXECUTE precompile input of a native rollup block.
    async fn remove_execute_input(&self, block_hash: H256) -> Result<(), RollupStoreError>;

    /// Removes the EXECUTE precompile inputs of the blocks up to `block_number`, included.
    async fn prune_execute_inputs(&self, block_number: BlockNumber)
    -> Result<(), RollupStoreError>;

    /// Moves the fee configs that an older version stored by block number to the hashes that
    /// `canonical_hash` returns for them, and removes the ones of the numbers without a hash.
    /// Returns how many have a hash.
    async fn move_fee_configs_by_number(
        &self,
        canonical_hash: &CanonicalHash<'_>,
    ) -> Result<u64, RollupStoreError>;
}
