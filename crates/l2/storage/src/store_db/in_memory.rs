use std::{
    collections::{BTreeMap, HashMap},
    fmt::Debug,
    sync::{Arc, Mutex, MutexGuard},
};

use crate::error::RollupStoreError;
use crate::prover_input;
use ethrex_common::{
    H256,
    types::{
        AccountUpdate, Blob, BlockNumber, balance_diff::BalanceDiff, batch::Batch,
        fee_config::FeeConfig,
    },
};
use ethrex_l2_common::prover::{ProverInputData, ProverOutput, ProverType};

use crate::api::{CanonicalHash, StoreEngineRollup};
use crate::store_db::next_seal_generation;

#[derive(Default, Clone)]
pub struct Store(Arc<Mutex<StoreInner>>);

#[derive(Default, Debug)]
struct StoreInner {
    /// Map of batches by block numbers
    batches_by_block: HashMap<BlockNumber, u64>,
    /// Map of l1 message hashes by batch numbers
    l1_out_message_hashes_by_batch: HashMap<u64, Vec<H256>>,
    /// Map of balance diffs by batch numbers
    balance_diffs_by_batch: HashMap<u64, Vec<BalanceDiff>>,
    /// Map of batch number to block numbers
    block_numbers_by_batch: HashMap<u64, Vec<BlockNumber>>,
    /// Map of batch number to deposit logs hash
    l1_in_messages_rolling_hashes: HashMap<u64, H256>,
    /// Map of batch number to L2 in message rolling hashes
    l2_in_message_rolling_hashes: HashMap<u64, Vec<(u64, H256)>>,
    /// Map of batch number to non-privileged transactions count
    non_privileged_transactions_by_batch: HashMap<u64, u64>,
    /// Map of batch number to state root
    state_roots: BTreeMap<u64, H256>,
    /// Map of batch number to the generation of the last batch sealed with it. It isn't removed with
    /// the batch, for the next one to have another.
    seal_generations: HashMap<u64, u64>,
    /// Map of batch number to the hash of its last block
    last_block_hashes: HashMap<u64, H256>,
    /// Map of batch number to blob
    blobs: HashMap<u64, Vec<Blob>>,
    /// (batch_number, verified_at_secs) for the latest batch verified on-chain
    latest_verified_batch_proof: (u64, u64),
    /// batch_number for latest proof sent to Aligned gateway
    latest_sent_to_aligned: u64,
    /// Metrics for transaction, deposits and messages count
    operations_counts: [u64; 3],
    /// Map of signatures from the sequencer by block hashes
    signatures_by_block: HashMap<H256, ethereum_types::Signature>,
    /// Map of signatures from the sequencer by batch numbers
    signatures_by_batch: HashMap<u64, ethereum_types::Signature>,
    /// Map of block number to account updates
    account_updates_by_block_number: HashMap<BlockNumber, Vec<AccountUpdate>>,
    /// Map of (ProverType, batch_number) to batch proof data
    batch_proofs: HashMap<(ProverType, u64), ProverOutput>,
    /// Map of batch number to commit transaction hash
    commit_txs: HashMap<u64, H256>,
    /// Map of batch number to verify transaction hash
    verify_txs: HashMap<u64, H256>,
    /// Map of batch number to serialized prover input data by prover version
    batch_prover_input: HashMap<u64, HashMap<String, Vec<u8>>>,
    /// Map of block hash to FeeConfig
    fee_config_by_block: HashMap<H256, FeeConfig>,
    /// Map of block hash to the number and the EXECUTE input of a native rollup block
    execute_inputs: HashMap<H256, (BlockNumber, Vec<u8>)>,
}

impl StoreInner {
    /// It changes nothing if it returns an error.
    fn seal_batch(&mut self, batch: Batch) -> Result<(), RollupStoreError> {
        let last_generation = self.seal_generations.get(&batch.number).copied();
        let seal_generation = next_seal_generation(batch.number, last_generation)?;
        // What is stored for its number, proofs and L1 transactions too, is of the batch it
        // replaces. The ones after that one go on from its last block, not from this one's.
        self.delete_batches_from(batch.number);
        self.seal_generations.insert(batch.number, seal_generation);
        let blocks: Vec<u64> = (batch.first_block..=batch.last_block).collect();

        for block_number in blocks.iter() {
            self.batches_by_block.insert(*block_number, batch.number);
        }

        self.block_numbers_by_batch.insert(batch.number, blocks);

        self.l1_out_message_hashes_by_batch
            .insert(batch.number, batch.l1_out_message_hashes);

        self.l1_in_messages_rolling_hashes
            .insert(batch.number, batch.l1_in_messages_rolling_hash);

        self.non_privileged_transactions_by_batch
            .insert(batch.number, batch.non_privileged_transactions);

        self.balance_diffs_by_batch
            .insert(batch.number, batch.balance_diffs);

        self.l2_in_message_rolling_hashes
            .insert(batch.number, batch.l2_in_message_rolling_hashes);

        self.blobs.insert(batch.number, batch.blobs_bundle.blobs);

        self.state_roots.insert(batch.number, batch.state_root);

        if let Some(last_block_hash) = batch.last_block_hash {
            self.last_block_hashes.insert(batch.number, last_block_hash);
        }
        if let Some(commit_tx) = batch.commit_tx {
            self.commit_txs.insert(batch.number, commit_tx);
        }
        if let Some(verify_tx) = batch.verify_tx {
            self.verify_txs.insert(batch.number, verify_tx);
        }
        Ok(())
    }

    /// Deletes everything that is stored for the batches from `first_batch` on.
    fn delete_batches_from(&mut self, first_batch: u64) {
        let is_kept = |batch: &u64| *batch < first_batch;
        self.batches_by_block.retain(|_, batch| is_kept(batch));
        self.l1_out_message_hashes_by_batch
            .retain(|batch, _| is_kept(batch));
        self.balance_diffs_by_batch
            .retain(|batch, _| is_kept(batch));
        self.block_numbers_by_batch
            .retain(|batch, _| is_kept(batch));
        self.l1_in_messages_rolling_hashes
            .retain(|batch, _| is_kept(batch));
        self.l2_in_message_rolling_hashes
            .retain(|batch, _| is_kept(batch));
        self.non_privileged_transactions_by_batch
            .retain(|batch, _| is_kept(batch));
        self.state_roots.retain(|batch, _| is_kept(batch));
        self.last_block_hashes.retain(|batch, _| is_kept(batch));
        self.blobs.retain(|batch, _| is_kept(batch));
        self.signatures_by_batch.retain(|batch, _| is_kept(batch));
        self.batch_proofs.retain(|(_, batch), _| is_kept(batch));
        self.commit_txs.retain(|batch, _| is_kept(batch));
        self.verify_txs.retain(|batch, _| is_kept(batch));
        self.batch_prover_input.retain(|batch, _| is_kept(batch));
    }

    /// Whether nothing is stored for any batch. What isn't looked at is only stored for batches that
    /// have a state root.
    fn has_no_batches(&self) -> bool {
        self.state_roots.is_empty()
            && self.commit_txs.is_empty()
            && self.verify_txs.is_empty()
            && self.batch_prover_input.is_empty()
    }

    /// Whether everything that reading batch 0 needs is stored.
    fn has_genesis_batch(&self) -> bool {
        self.block_numbers_by_batch.contains_key(&0)
            && self.state_roots.contains_key(&0)
            && self.l1_in_messages_rolling_hashes.contains_key(&0)
            && self.non_privileged_transactions_by_batch.contains_key(&0)
            && self.l2_in_message_rolling_hashes.contains_key(&0)
    }

    /// The generation of the batch that is sealed with this number, if there is any.
    fn seal_generation(&self, batch_number: u64) -> Option<u64> {
        let is_sealed = self.state_roots.contains_key(&batch_number);
        is_sealed.then(|| {
            let generation = self.seal_generations.get(&batch_number);
            generation.copied().unwrap_or_default()
        })
    }

    /// A copy of a batch, its generation and its signature.
    fn copy_of_batch(&self, number: u64) -> Self {
        fn only<T: Clone>(map: &HashMap<u64, T>, number: u64) -> HashMap<u64, T> {
            let value = map.get(&number).cloned();
            value.map(|value| (number, value)).into_iter().collect()
        }
        let state_root = self.state_roots.get(&number).copied();
        Self {
            l1_out_message_hashes_by_batch: only(&self.l1_out_message_hashes_by_batch, number),
            balance_diffs_by_batch: only(&self.balance_diffs_by_batch, number),
            block_numbers_by_batch: only(&self.block_numbers_by_batch, number),
            l1_in_messages_rolling_hashes: only(&self.l1_in_messages_rolling_hashes, number),
            l2_in_message_rolling_hashes: only(&self.l2_in_message_rolling_hashes, number),
            non_privileged_transactions_by_batch: only(
                &self.non_privileged_transactions_by_batch,
                number,
            ),
            state_roots: state_root.map(|root| (number, root)).into_iter().collect(),
            seal_generations: only(&self.seal_generations, number),
            last_block_hashes: only(&self.last_block_hashes, number),
            blobs: only(&self.blobs, number),
            signatures_by_batch: only(&self.signatures_by_batch, number),
            commit_txs: only(&self.commit_txs, number),
            verify_txs: only(&self.verify_txs, number),
            ..Default::default()
        }
    }

    /// Whether `batch` has blocks, and it and its first block come right after the last sealed
    /// batch.
    fn is_next_batch(&self, batch: &Batch) -> bool {
        let Some(last_batch) = self.state_roots.keys().max() else {
            return false;
        };
        let last_block = self
            .block_numbers_by_batch
            .get(last_batch)
            .and_then(|blocks| blocks.last());
        last_batch.checked_add(1) == Some(batch.number)
            && last_block.and_then(|block| block.checked_add(1)) == Some(batch.first_block)
            && batch.first_block <= batch.last_block
    }
}

fn serialize_prover_input(prover_input: &ProverInputData) -> Result<Vec<u8>, RollupStoreError> {
    prover_input::encode(prover_input)
        .map_err(|e| RollupStoreError::Custom(format!("Failed to serialize prover input: {e}")))
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }
    fn inner(&self) -> Result<MutexGuard<'_, StoreInner>, RollupStoreError> {
        self.0
            .lock()
            .map_err(|_| RollupStoreError::Custom("Failed to lock the store".to_string()))
    }
}

#[async_trait::async_trait]
impl StoreEngineRollup for Store {
    async fn get_batch_number_by_block(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<u64>, RollupStoreError> {
        Ok(self.inner()?.batches_by_block.get(&block_number).copied())
    }

    async fn get_l1_out_message_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<H256>>, RollupStoreError> {
        Ok(self
            .inner()?
            .l1_out_message_hashes_by_batch
            .get(&batch_number)
            .cloned())
    }

    async fn get_balance_diffs_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BalanceDiff>>, RollupStoreError> {
        Ok(self
            .inner()?
            .balance_diffs_by_batch
            .get(&batch_number)
            .cloned())
    }

    /// Returns the block numbers for a given batch_number
    async fn get_block_numbers_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<BlockNumber>>, RollupStoreError> {
        let block_numbers = self
            .inner()?
            .block_numbers_by_batch
            .get(&batch_number)
            .cloned();
        Ok(block_numbers)
    }

    async fn get_l1_in_messages_rolling_hash_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        Ok(self
            .inner()?
            .l1_in_messages_rolling_hashes
            .get(&batch_number)
            .cloned())
    }

    async fn get_l2_in_message_rolling_hashes_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<(u64, H256)>>, RollupStoreError> {
        Ok(self
            .inner()?
            .l2_in_message_rolling_hashes
            .get(&batch_number)
            .cloned())
    }

    async fn get_state_root_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        Ok(self.inner()?.state_roots.get(&batch_number).cloned())
    }

    async fn get_last_block_hash_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        Ok(self.inner()?.last_block_hashes.get(&batch_number).copied())
    }

    async fn get_blob_bundle_by_batch_number(
        &self,
        batch_number: u64,
    ) -> Result<Option<Vec<Blob>>, RollupStoreError> {
        Ok(self.inner()?.blobs.get(&batch_number).cloned())
    }

    async fn get_commit_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        Ok(self.inner()?.commit_txs.get(&batch_number).cloned())
    }

    async fn store_commit_tx_by_batch(
        &self,
        batch_number: u64,
        commit_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.inner()?.commit_txs.insert(batch_number, commit_tx);
        Ok(())
    }

    async fn get_verify_tx_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<H256>, RollupStoreError> {
        Ok(self.inner()?.verify_txs.get(&batch_number).cloned())
    }

    async fn store_verify_tx_by_batch(
        &self,
        batch_number: u64,
        verify_tx: H256,
    ) -> Result<(), RollupStoreError> {
        self.inner()?.verify_txs.insert(batch_number, verify_tx);
        Ok(())
    }

    async fn contains_batch(&self, batch_number: &u64) -> Result<bool, RollupStoreError> {
        Ok(self
            .inner()?
            .block_numbers_by_batch
            .contains_key(batch_number))
    }

    async fn update_operations_count(
        &self,
        transaction_inc: u64,
        privileged_tx_inc: u64,
        messages_inc: u64,
    ) -> Result<(), RollupStoreError> {
        let mut inner = self.inner()?;
        inner.operations_counts[0] += transaction_inc;
        inner.operations_counts[1] += privileged_tx_inc;
        inner.operations_counts[2] += messages_inc;
        Ok(())
    }

    async fn get_operations_count(&self) -> Result<[u64; 3], RollupStoreError> {
        Ok(self.inner()?.operations_counts)
    }

    async fn store_signature_by_block(
        &self,
        block_hash: H256,
        signature: ethereum_types::Signature,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .signatures_by_block
            .insert(block_hash, signature);
        Ok(())
    }

    async fn get_signature_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        Ok(self.inner()?.signatures_by_block.get(&block_hash).cloned())
    }

    async fn store_signature_by_batch(
        &self,
        batch_number: u64,
        seal_generation: u64,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        let mut inner = self.inner()?;
        if inner.seal_generation(batch_number) != Some(seal_generation) {
            return Ok(false);
        }
        inner.signatures_by_batch.insert(batch_number, signature);
        Ok(true)
    }

    async fn get_signature_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<ethereum_types::Signature>, RollupStoreError> {
        Ok(self
            .inner()?
            .signatures_by_batch
            .get(&batch_number)
            .cloned())
    }

    async fn get_latest_verified_batch_proof(&self) -> Result<(u64, u64), RollupStoreError> {
        Ok(self.inner()?.latest_verified_batch_proof)
    }

    async fn set_latest_verified_batch_proof(
        &self,
        batch_number: u64,
        verified_at: u64,
    ) -> Result<(), RollupStoreError> {
        self.inner()?.latest_verified_batch_proof = (batch_number, verified_at);
        Ok(())
    }

    async fn get_latest_sent_to_aligned(&self) -> Result<u64, RollupStoreError> {
        Ok(self.inner()?.latest_sent_to_aligned)
    }

    async fn set_latest_sent_to_aligned(&self, batch_number: u64) -> Result<(), RollupStoreError> {
        self.inner()?.latest_sent_to_aligned = batch_number;
        Ok(())
    }

    async fn get_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Vec<AccountUpdate>>, RollupStoreError> {
        Ok(self
            .inner()?
            .account_updates_by_block_number
            .get(&block_number)
            .cloned())
    }

    async fn store_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
        account_updates: Vec<AccountUpdate>,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .account_updates_by_block_number
            .insert(block_number, account_updates);
        Ok(())
    }

    async fn delete_account_updates_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .account_updates_by_block_number
            .remove(&block_number);
        Ok(())
    }

    async fn store_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        seal_generation: u64,
        proof_type: ProverType,
        proof: ProverOutput,
    ) -> Result<bool, RollupStoreError> {
        let mut inner = self.inner()?;
        if inner.seal_generation(batch_number) != Some(seal_generation) {
            return Ok(false);
        }
        inner.batch_proofs.insert((proof_type, batch_number), proof);
        Ok(true)
    }

    async fn get_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<Option<ProverOutput>, RollupStoreError> {
        Ok(self
            .inner()?
            .batch_proofs
            .get(&(proof_type, batch_number))
            .cloned())
    }

    async fn get_non_privileged_transactions_by_batch(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError> {
        Ok(self
            .inner()?
            .non_privileged_transactions_by_batch
            .get(&batch_number)
            .cloned())
    }

    async fn revert_to_batch(&self, batch_number: u64) -> Result<(), RollupStoreError> {
        let mut inner = self.inner()?;
        if let Some(first_reverted) = batch_number.checked_add(1) {
            inner.delete_batches_from(first_reverted);
        }
        let last_kept_block = inner.batches_by_block.keys().max().copied();
        let last_kept_block = last_kept_block.unwrap_or_default();
        inner
            .account_updates_by_block_number
            .retain(|block_number, _| *block_number <= last_kept_block);
        Ok(())
    }

    async fn snapshot_of_batch(
        &self,
        batch_number: u64,
    ) -> Result<Arc<dyn StoreEngineRollup>, RollupStoreError> {
        let copy = self.inner()?.copy_of_batch(batch_number);
        Ok(Arc::new(Self(Arc::new(Mutex::new(copy)))))
    }

    async fn seal_genesis_batch(&self, genesis: Batch) -> Result<(), RollupStoreError> {
        let mut inner = self.inner()?;
        if inner.has_genesis_batch() {
            return Ok(());
        }
        if !inner.has_no_batches() {
            return Err(RollupStoreError::MissingGenesisBatch);
        }
        inner.seal_batch(genesis)
    }

    async fn get_seal_generation(
        &self,
        batch_number: u64,
    ) -> Result<Option<u64>, RollupStoreError> {
        Ok(self.inner()?.seal_generation(batch_number))
    }

    async fn seal_batch(&self, batch: Batch) -> Result<(), RollupStoreError> {
        self.inner()?.seal_batch(batch)
    }

    async fn seal_batch_with_prover_input(
        &self,
        batch: Batch,
        prover_version: &str,
        prover_input_data: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        let batch_number = batch.number;
        let prover_input = serialize_prover_input(&prover_input_data)?;
        let mut inner = self.inner()?;
        inner.seal_batch(batch)?;
        inner
            .batch_prover_input
            .entry(batch_number)
            .or_default()
            .insert(prover_version.to_string(), prover_input);
        Ok(())
    }

    async fn seal_next_batch(
        &self,
        batch: Batch,
        signature: ethereum_types::Signature,
    ) -> Result<bool, RollupStoreError> {
        let mut inner = self.inner()?;
        if !inner.is_next_batch(&batch) {
            return Ok(false);
        }
        // In this order: sealing the batch deletes the signature of its number.
        let batch_number = batch.number;
        inner.seal_batch(batch)?;
        inner.signatures_by_batch.insert(batch_number, signature);
        Ok(true)
    }

    async fn delete_proof_by_batch_and_type(
        &self,
        batch_number: u64,
        proof_type: ProverType,
    ) -> Result<(), RollupStoreError> {
        let mut inner = self.inner()?;
        inner.batch_proofs.remove(&(proof_type, batch_number));
        Ok(())
    }

    async fn get_last_batch_number(&self) -> Result<Option<u64>, RollupStoreError> {
        Ok(self.inner()?.state_roots.keys().max().cloned())
    }

    async fn store_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
        prover_input: ProverInputData,
    ) -> Result<(), RollupStoreError> {
        let prover_input = serialize_prover_input(&prover_input)?;

        self.inner()?
            .batch_prover_input
            .entry(batch_number)
            .or_default()
            .insert(prover_version.to_string(), prover_input);

        Ok(())
    }

    async fn contains_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<bool, RollupStoreError> {
        Ok(self
            .inner()?
            .batch_prover_input
            .get(&batch_number)
            .is_some_and(|inputs| inputs.contains_key(prover_version)))
    }

    async fn get_prover_input_by_batch_and_version(
        &self,
        batch_number: u64,
        prover_version: &str,
    ) -> Result<Option<ProverInputData>, RollupStoreError> {
        let Some(witness_bytes) = self
            .inner()?
            .batch_prover_input
            .get(&batch_number)
            .and_then(|inputs| inputs.get(prover_version))
            .cloned()
        else {
            return Ok(None);
        };

        let prover_input = prover_input::decode(&witness_bytes).map_err(|e| {
            RollupStoreError::Custom(format!(
                "Failed to deserialize prover input for batch {batch_number} and version {prover_version}: {e}",
            ))
        })?;

        Ok(Some(prover_input))
    }

    async fn store_fee_config_by_block(
        &self,
        block_hash: H256,
        fee_config: FeeConfig,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .fee_config_by_block
            .insert(block_hash, fee_config);
        Ok(())
    }

    async fn get_fee_config_by_block(
        &self,
        block_hash: H256,
    ) -> Result<Option<FeeConfig>, RollupStoreError> {
        Ok(self.inner()?.fee_config_by_block.get(&block_hash).cloned())
    }

    async fn move_fee_configs_by_number(
        &self,
        _canonical_hash: &CanonicalHash<'_>,
    ) -> Result<u64, RollupStoreError> {
        // Nothing here is from an older version.
        Ok(0)
    }

    async fn store_execute_input(
        &self,
        block_number: BlockNumber,
        block_hash: H256,
        input: Vec<u8>,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .execute_inputs
            .insert(block_hash, (block_number, input));
        Ok(())
    }

    async fn get_execute_input(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<u8>>, RollupStoreError> {
        Ok(self
            .inner()?
            .execute_inputs
            .get(&block_hash)
            .map(|(_, input)| input.clone()))
    }

    async fn remove_execute_input(&self, block_hash: H256) -> Result<(), RollupStoreError> {
        self.inner()?.execute_inputs.remove(&block_hash);
        Ok(())
    }

    async fn prune_execute_inputs(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), RollupStoreError> {
        self.inner()?
            .execute_inputs
            .retain(|_, (number, _)| *number > block_number);
        Ok(())
    }
}

impl Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("In Memory L2 Store").finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ethrex_common::{
        U256,
        types::{Block, BlockBody, EIP1559Transaction, Transaction},
    };
    use futures::executor::block_on;

    /// A row without the tag of the current layout is read as one with `u64` fee caps.
    #[test]
    fn prover_inputs_are_read_in_the_layout_they_are_stored_in() {
        let transaction = EIP1559Transaction {
            max_fee_per_gas: U256::MAX,
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![Transaction::EIP1559Transaction(transaction)],
            ..Default::default()
        };
        let block = Block::new(Default::default(), body);
        let input = || ProverInputData {
            blocks: vec![block.clone()],
            execution_witness: Default::default(),
            elasticity_multiplier: 2,
            blob_commitment: [0; 48],
            blob_proof: [0; 48],
            fee_configs: Vec::new(),
        };
        let store = Store::new();
        let batch = Batch {
            number: 1,
            ..Default::default()
        };
        block_on(store.seal_batch_with_prover_input(batch, "sealed", input())).unwrap();
        block_on(store.store_prover_input_by_batch_and_version(1, "stored", input())).unwrap();
        for version in ["sealed", "stored"] {
            let read = block_on(store.get_prover_input_by_batch_and_version(1, version));
            let blocks = read.unwrap().unwrap().blocks;
            assert_eq!(blocks, std::slice::from_ref(&block), "{version}");
        }
    }

    /// Otherwise the proof of a batch that was replaced could be taken for one of the last batch.
    #[test]
    fn no_batch_is_sealed_without_a_generation_of_its_own() {
        let store = Store::new();
        let batch = Batch {
            number: 1,
            ..Default::default()
        };
        block_on(store.seal_batch(batch.clone())).unwrap();
        for last in [u64::MAX, u64::MAX / 2] {
            store.inner().unwrap().seal_generations.insert(1, last);
            let replacement = Batch {
                state_root: H256::repeat_byte(1),
                ..batch.clone()
            };

            let sealed = block_on(store.seal_batch(replacement));

            assert!(matches!(
                sealed,
                Err(RollupStoreError::NoSealGenerationLeft(1))
            ));
            let state_root = block_on(store.get_state_root_by_batch_number(1)).unwrap();
            assert_eq!(state_root, Some(batch.state_root));
            let generation = block_on(store.get_seal_generation(1)).unwrap();
            assert_eq!(generation, Some(last));
        }
    }
}
