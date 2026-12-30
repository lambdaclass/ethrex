/// Utility functions for state reconstruction.
/// Used by the based block fetcher and reconstruct command.
use ethereum_types::H256;
use ethrex_common::types::BlobsBundle;
use ethrex_common::types::balance_diff::BalanceDiff;
use ethrex_common::{
    U256,
    types::{Block, PrivilegedL2Transaction, batch::Batch},
};

use ethrex_l2_common::messages::{L2Message, get_balance_diffs, get_block_l2_out_messages};
use ethrex_l2_common::privileged_transactions::{
    get_block_l1_in_messages, get_block_l2_in_messages,
};
use ethrex_l2_common::{
    messages::{L1Message, get_block_l1_messages, get_l1_message_hash},
    privileged_transactions::compute_privileged_transactions_hash,
};
use ethrex_storage::Store;
use std::collections::BTreeMap;

use crate::utils::error::UtilsError;

/// Makes the batch with the given blocks, which must have been executed on `store`.
pub async fn get_batch(
    store: &Store,
    batch: &[Block],
    batch_number: U256,
    commit_tx: Option<H256>,
    blobs_bundle: BlobsBundle,
    chain_id: u64,
) -> Result<Batch, UtilsError> {
    let l1_in_messages: Vec<PrivilegedL2Transaction> = batch
        .iter()
        .flat_map(|block| get_block_l1_in_messages(&block.body.transactions, chain_id))
        .collect();
    let l1_in_messages_hashes = l1_in_messages
        .iter()
        .filter_map(|tx| tx.get_privileged_hash())
        .collect();
    let l1_in_messages_rolling_hash = compute_privileged_transactions_hash(l1_in_messages_hashes)?;

    let l2_in_messages: Vec<PrivilegedL2Transaction> = batch
        .iter()
        .flat_map(|block| get_block_l2_in_messages(&block.body.transactions, chain_id))
        .collect();

    let mut l2_in_message_hashes = BTreeMap::new();
    for tx in &l2_in_messages {
        let tx_hash = tx
            .get_privileged_hash()
            .ok_or(UtilsError::InvalidPrivilegedTransaction)?;
        l2_in_message_hashes
            .entry(tx.chain_id)
            .or_insert_with(Vec::new)
            .push(tx_hash);
    }
    let mut l2_in_message_rolling_hashes = Vec::new();
    for (chain_id, hashes) in &l2_in_message_hashes {
        let rolling_hash = compute_privileged_transactions_hash(hashes.clone())?;
        l2_in_message_rolling_hashes.push((*chain_id, rolling_hash));
    }

    let non_privileged_transactions_usize = batch
        .iter()
        .map(|block| block.body.transactions.len())
        .sum::<usize>()
        - l1_in_messages.len()
        - l2_in_messages.len();

    let non_privileged_transactions: u64 = non_privileged_transactions_usize.try_into()?;

    let first_block = batch.first().ok_or(UtilsError::RetrievalError(
        "Batch is empty. This shouldn't happen.".to_owned(),
    ))?;

    let last_block = batch.last().ok_or(UtilsError::RetrievalError(
        "Batch is empty. This shouldn't happen.".to_owned(),
    ))?;

    let new_state_root = store
        .state_trie(last_block.hash())?
        .ok_or(UtilsError::InconsistentStorage(
            "This block should be in the store".to_owned(),
        ))?
        .hash_no_commit(&ethrex_common::NativeCrypto);

    let (l1_out_message_hashes, balance_diffs) =
        get_batch_message_hashes_and_balance_diffs(store, batch, chain_id).await?;

    Ok(Batch {
        number: u64::try_from(batch_number)
            .map_err(|_| UtilsError::RetrievalError("batch_number overflows u64".to_owned()))?,
        first_block: first_block.header.number,
        last_block: last_block.header.number,
        last_block_hash: Some(last_block.hash()),
        state_root: new_state_root,
        l1_in_messages_rolling_hash,
        l2_in_message_rolling_hashes,
        l1_out_message_hashes,
        non_privileged_transactions,
        blobs_bundle,
        commit_tx,
        verify_tx: None,
        balance_diffs,
    })
}

async fn get_batch_message_hashes_and_balance_diffs(
    store: &Store,
    batch: &[Block],
    chain_id: u64,
) -> Result<(Vec<H256>, Vec<BalanceDiff>), UtilsError> {
    let mut l1_message_hashes = Vec::new();
    let mut l2_messages = Vec::new();

    for block in batch {
        let (l1_block_messages, l2_block_messages) =
            extract_block_messages(store, block, chain_id).await?;

        for l1_msg in l1_block_messages.iter() {
            l1_message_hashes.push(get_l1_message_hash(l1_msg));
        }

        for l2_msg in l2_block_messages.iter() {
            l2_messages.push(l2_msg.clone());
        }
    }

    let balance_diffs = get_balance_diffs(&l2_messages);

    Ok((l1_message_hashes, balance_diffs))
}

/// Reads the receipts by the block's hash: another block can become the one at its height at any
/// time.
async fn extract_block_messages(
    store: &Store,
    block: &Block,
    chain_id: u64,
) -> Result<(Vec<L1Message>, Vec<L2Message>), UtilsError> {
    let receipts = store.get_receipts_for_block(&block.hash()).await?;
    if receipts.len() != block.body.transactions.len() {
        return Err(UtilsError::RetrievalError(
            "Transactions in a block should have a receipt".to_owned(),
        ));
    }
    Ok((
        get_block_l1_messages(&receipts),
        get_block_l2_out_messages(&receipts, chain_id),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_common::types::{
        BlockBody, BlockHeader, EIP1559Transaction, Genesis, Log, Receipt, Transaction, TxType,
    };
    use ethrex_l2_common::messages::{L1MESSAGE_EVENT_SELECTOR, MESSENGER_ADDRESS};
    use ethrex_storage::EngineType;

    /// The receipt of a transaction that sends a message to L1, and the message's hash.
    fn message_receipt(id: u8) -> (Receipt, H256) {
        let log = Log {
            address: MESSENGER_ADDRESS,
            topics: vec![
                *L1MESSAGE_EVENT_SELECTOR,
                H256::zero(),
                H256::repeat_byte(id),
                H256::from_low_u64_be(id.into()),
            ],
            data: Bytes::new(),
        };
        let receipt = Receipt::new(TxType::EIP1559, true, 21_000, vec![log]);
        let messages = get_block_l1_messages(std::slice::from_ref(&receipt));
        (receipt, get_l1_message_hash(messages.first().unwrap()))
    }

    /// Another block can become the canonical one at any time, with other transactions or with
    /// other receipts for as many of them.
    #[tokio::test]
    async fn a_batch_has_the_transactions_and_messages_of_its_own_blocks() {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        let state_root = store.get_block_header(0).unwrap().unwrap().state_root;
        let block = |extra_data, transactions| Block {
            header: BlockHeader {
                number: 1,
                state_root,
                extra_data: Bytes::from_static(extra_data),
                ..Default::default()
            },
            body: BlockBody {
                transactions: vec![
                    Transaction::EIP1559Transaction(EIP1559Transaction::default());
                    transactions
                ],
                ..BlockBody::empty()
            },
        };
        let make_canonical = async |hash| {
            store
                .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
                .await
                .unwrap();
        };
        let [first, second, third] = [1, 2, 3].map(message_receipt);
        let batch_of = async |block: &Block| {
            let blocks = std::slice::from_ref(block);
            let blobs_bundle = BlobsBundle::default();
            get_batch(&store, blocks, U256::one(), None, blobs_bundle, 1).await
        };
        let fetched = block(b"fetched", 2);
        store.add_block(fetched.clone()).await.unwrap();
        make_canonical(fetched.hash()).await;

        // Without its receipts, there is no batch.
        assert!(matches!(
            batch_of(&fetched).await,
            Err(UtilsError::RetrievalError(_))
        ));
        store
            .add_receipts(fetched.hash(), vec![first.0, second.0])
            .await
            .unwrap();

        for (extra_data, other_receipts) in [
            (b"other".as_slice(), vec![third.0; 2]),
            (b"empty".as_slice(), vec![]),
        ] {
            let other = block(extra_data, other_receipts.len());
            store.add_block(other.clone()).await.unwrap();
            store
                .add_receipts(other.hash(), other_receipts)
                .await
                .unwrap();
            make_canonical(other.hash()).await;

            let batch = batch_of(&fetched).await.unwrap();

            assert_eq!(batch.last_block_hash, Some(fetched.hash()));
            assert_eq!(batch.non_privileged_transactions, 2);
            assert_eq!(batch.l1_out_message_hashes, [first.1, second.1]);
        }
    }
}
