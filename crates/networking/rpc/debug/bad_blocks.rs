use ethrex_common::{H256, types::Block};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    RpcApiContext, RpcErr, RpcHandler,
    types::{
        block::{BlockBodyWrapper, FullBlockBody, RpcBlock},
        transaction::RpcTransaction,
    },
};

pub struct GetBadBlocksRequest;

/// A single entry returned by `debug_getBadBlocks`, mirroring geth's `BadBlockArgs`.
#[derive(Serialize)]
struct BadBlock {
    hash: H256,
    block: RpcBlock,
    rlp: String,
}

/// Like [`RpcBlock::build`] with full transactions, for a block that failed validation. An
/// invalid signature may be the reason it did, so a transaction whose sender cannot be
/// recovered is reported with the zero address as `from`, as geth does.
fn build_bad_block(block: Block, hash: H256) -> RpcBlock {
    let size = block.length() as u64;
    let Block { header, body } = block;
    let transactions = body
        .transactions
        .into_iter()
        .enumerate()
        .map(|(index, tx)| {
            let from = tx.sender(&NativeCrypto).unwrap_or_default();
            RpcTransaction::build_with_sender(
                tx,
                Some(header.number),
                Some(hash),
                Some(index),
                from,
            )
        })
        .collect();
    RpcBlock {
        hash,
        size,
        body: BlockBodyWrapper::Full(FullBlockBody {
            transactions,
            uncles: body.ommers.iter().map(|ommer| ommer.hash()).collect(),
            withdrawals: body.withdrawals.unwrap_or_default(),
        }),
        header,
    }
}

impl RpcHandler for GetBadBlocksRequest {
    fn parse(_params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(GetBadBlocksRequest)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Requested bad blocks");

        let bad_blocks = context.storage.get_bad_blocks().await?;
        let mut results = Vec::with_capacity(bad_blocks.len());
        for block in bad_blocks {
            let hash = block.hash();
            let rlp = format!("0x{}", hex::encode(block.encode_to_vec()));
            results.push(BadBlock {
                hash,
                block: build_bad_block(block, hash),
                rlp,
            });
        }

        serde_json::to_value(results).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        default_context_with_storage, legacy_tx_for_test, setup_store, tx_with_tip,
    };
    use ethrex_common::{
        Address, U256,
        types::{BlockBody, BlockHeader, Transaction},
    };

    fn block_at(number: u64, transactions: Vec<Transaction>) -> Block {
        Block::new(
            BlockHeader {
                number,
                ..Default::default()
            },
            BlockBody {
                transactions,
                ommers: vec![],
                withdrawals: None,
            },
        )
    }

    /// A bad block with a transaction whose sender cannot be recovered is still listed, and
    /// does not hide the other transactions or the other bad blocks.
    #[tokio::test]
    async fn unrecoverable_sender_does_not_fail_the_request() {
        let signed = legacy_tx_for_test(1);
        let sender = signed.sender(&NativeCrypto).expect("valid signature");
        // Its signature is all zeros.
        let unsigned = tx_with_tip(U256::one());
        assert!(unsigned.sender(&NativeCrypto).is_err());

        let invalid_signature = block_at(2, vec![unsigned, signed.clone()]);
        let ordinary = block_at(1, vec![signed]);
        let storage = setup_store().await;
        for block in [&invalid_signature, &ordinary] {
            storage.add_bad_block(block.clone()).await.unwrap();
        }
        let context = default_context_with_storage(storage).await;

        let result = GetBadBlocksRequest
            .handle(context.clone())
            .await
            .expect("bad blocks are listed");

        let entries = result.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        for (entry, block) in entries.iter().zip([&invalid_signature, &ordinary]) {
            assert_eq!(entry["hash"], serde_json::json!(block.hash()));
            assert_eq!(
                entry["rlp"],
                format!("0x{}", hex::encode(block.encode_to_vec()))
            );
        }
        let from = |entry: usize, tx: usize| &entries[entry]["block"]["transactions"][tx]["from"];
        assert_eq!(*from(0, 0), serde_json::json!(Address::zero()));
        assert_eq!(*from(0, 1), serde_json::json!(sender));
        assert_eq!(*from(1, 0), serde_json::json!(sender));

        // The block with only recoverable senders is built as any other block is.
        let hash = ordinary.hash();
        let expected = RpcBlock::build(ordinary.header, ordinary.body, hash, true).unwrap();
        assert_eq!(
            entries[1]["block"],
            serde_json::to_value(&expected).unwrap()
        );
    }
}
