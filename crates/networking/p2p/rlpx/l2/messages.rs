use super::signed_queue::SignedItem;
use crate::rlpx::{
    eth::decoded_memory::{
        MAX_BLOCK_TRANSACTIONS_MEMORY, check_memory, check_transactions_memory, grown_list_memory,
        items,
    },
    message::{Message, RLPxMessage},
    utils::{snappy_compress, snappy_decompress},
};
use bytes::{BufMut, Bytes};
use ethrex_common::utils::keccak;
use ethrex_common::{
    H256, Signature,
    types::{
        Block, BlockHeader,
        balance_diff::{AssetDiff, BalanceDiff},
        batch::Batch,
        blobs_bundle::BlobsBundle,
        fee_config::FeeConfig,
    },
};
use ethrex_rlp::decode::RLPDecode as _;
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_rlp::error::{RLPDecodeError, RLPEncodeError};
use ethrex_rlp::structs::{Decoder, Encoder};
use std::{ops::Deref as _, sync::Arc};

#[derive(Debug, Clone)]
pub struct NewBlock {
    // Not ideal to have an Arc here, but without it, clippy complains
    // that this struct is bigger than the other variant when used in the
    // L2Message enum definition. Since we don't modify this
    // block field, we don't need a Box, and we also get the benefit
    // of (almost) freely cloning the pointer instead of the block iself
    // when broadcasting this message.
    pub block: Arc<Block>,
    pub signature: Signature,
    pub fee_config: FeeConfig,
}

impl RLPxMessage for NewBlock {
    const CODE: u8 = 0x0;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.block.deref().clone())
            .encode_field(&self.signature)
            .encode_field(&self.fee_config.to_vec())
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (block, decoder) = decoder.get_encoded_item_ref()?;
        let (_header, body) = Decoder::new(block)?.get_encoded_item_ref()?;
        let (transactions, _) = body.get_encoded_item_ref()?;
        check_transactions_memory(transactions, MAX_BLOCK_TRANSACTIONS_MEMORY)?;
        let block = Block::decode(block)?;
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (fee_config_bytes, decoder): (Vec<u8>, _) = decoder.decode_field("fee_config")?;
        decoder.finish()?;
        let fee_config = FeeConfig::decode_exact(&fee_config_bytes)
            .map_err(|e| RLPDecodeError::Custom(format!("fee_config decode: {e}")))?;
        Ok(NewBlock {
            block: Arc::new(block),
            signature,
            fee_config,
        })
    }
}

impl SignedItem for NewBlock {
    fn number(&self) -> u64 {
        self.block.header.number
    }

    fn size(&self) -> usize {
        self.block.length()
    }
}

#[derive(Debug, Clone)]
pub struct BatchSealed {
    batch: Arc<Batch>,
    pub signature: Signature,
}

impl BatchSealed {
    /// Leaves out what the signature doesn't cover, because any peer relaying the batch could set
    /// it: the L1 transactions, which each node gets from L1, and the blob commitments and proofs,
    /// which it rebuilds from the blobs.
    pub fn new(batch: Batch, signature: Signature) -> Self {
        Self {
            batch: Arc::new(Batch {
                commit_tx: None,
                verify_tx: None,
                blobs_bundle: BlobsBundle {
                    blobs: batch.blobs_bundle.blobs,
                    ..Default::default()
                },
                ..batch
            }),
            signature,
        }
    }

    pub fn batch(&self) -> &Arc<Batch> {
        &self.batch
    }
}

impl SignedItem for BatchSealed {
    fn number(&self) -> u64 {
        self.batch.number
    }

    fn size(&self) -> usize {
        let batch = &self.batch;
        [
            batch.blobs_bundle.blobs.length(),
            batch.l2_in_message_rolling_hashes.length(),
            batch.l1_out_message_hashes.length(),
            batch.balance_diffs.length(),
        ]
        .into_iter()
        .fold(size_of::<Batch>(), usize::saturating_add)
    }
}

/// The chain a message is signed for. Deployments can share a sequencer key, so a signature that
/// didn't commit to its chain would be valid on every one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainIdentity {
    pub chain_id: u64,
    pub genesis_hash: H256,
}

impl ChainIdentity {
    fn start_preimage(&self, domain: &[u8]) -> Vec<u8> {
        let mut preimage = domain.to_vec();
        preimage.extend_from_slice(&self.chain_id.to_be_bytes());
        preimage.extend_from_slice(self.genesis_hash.as_bytes());
        preimage
    }
}

/// The leading `0x19` keeps these preimages from ever being a valid Ethereum transaction, which
/// the same committer key also signs.
const NEW_BLOCK_DOMAIN: &[u8] = b"\x19ethrex-l2-new-block-v1";
const BATCH_SEALED_DOMAIN: &[u8] = b"\x19ethrex-l2-batch-sealed-v1";

pub fn new_block_signing_preimage(
    chain: &ChainIdentity,
    header: &BlockHeader,
    fee_config: &FeeConfig,
) -> Bytes {
    let mut preimage = chain.start_preimage(NEW_BLOCK_DOMAIN);
    preimage.extend_from_slice(header.hash().as_bytes());
    preimage.extend_from_slice(&fee_config.to_vec());
    preimage.into()
}

pub fn new_block_hash(chain: &ChainIdentity, header: &BlockHeader, fee_config: &FeeConfig) -> H256 {
    keccak(new_block_signing_preimage(chain, header, fee_config))
}

/// Commits to large fields by hash, so a remote signer never receives blobs. Leaves out
/// `commit_tx` and `verify_tx`, set after the batch is sealed, and the blob commitments and
/// proofs, which the rollup store doesn't keep but rebuilds from the blobs for the current fork.
pub fn batch_signing_preimage(chain: &ChainIdentity, batch: &Batch) -> Bytes {
    let mut preimage = chain.start_preimage(BATCH_SEALED_DOMAIN);
    preimage.extend_from_slice(&batch.number.to_be_bytes());
    preimage.extend_from_slice(&batch.first_block.to_be_bytes());
    preimage.extend_from_slice(&batch.last_block.to_be_bytes());
    preimage.extend_from_slice(batch.state_root.as_bytes());
    preimage.extend_from_slice(batch.l1_in_messages_rolling_hash.as_bytes());
    preimage
        .extend_from_slice(keccak(batch.l2_in_message_rolling_hashes.encode_to_vec()).as_bytes());
    preimage.extend_from_slice(&batch.non_privileged_transactions.to_be_bytes());
    preimage.extend_from_slice(keccak(batch.l1_out_message_hashes.encode_to_vec()).as_bytes());
    preimage.extend_from_slice(keccak(batch.blobs_bundle.blobs.encode_to_vec()).as_bytes());
    preimage.extend_from_slice(keccak(batch.balance_diffs.encode_to_vec()).as_bytes());
    preimage.into()
}

pub fn batch_hash(chain: &ChainIdentity, batch: &Batch) -> H256 {
    keccak(batch_signing_preimage(chain, batch))
}

/// Most memory the balance diffs of a batch may take. A batch has one for each chain it sends
/// messages to, and long lists of messages and assets take at most three times what they do
/// encoded, so only a batch with messages to tens of thousands of chains would take more.
const MAX_BALANCE_DIFFS_MEMORY: usize = 64 * 1024 * 1024;

/// Decodes the next field as the balance diffs of a batch, at most [`MAX_BALANCE_DIFFS_MEMORY`] of
/// them. They are measured before any is decoded: an empty one is encoded in 4 bytes and takes 112.
fn decode_balance_diffs(
    decoder: Decoder<'_>,
) -> Result<(Vec<BalanceDiff>, Decoder<'_>), RLPDecodeError> {
    let (list, rest) = decoder.get_encoded_item_ref()?;
    let memory = balance_diffs_memory(list);
    check_memory("balance diffs", memory, MAX_BALANCE_DIFFS_MEMORY)?;
    Ok((Vec::decode(list)?, rest))
}

/// Memory the encoded list of balance diffs `list` takes once decoded. Neither a balance diff nor
/// an asset diff is a list of its own: the four fields of each follow those of the one before.
fn balance_diffs_memory(list: &[u8]) -> usize {
    let mut fields = items(list);
    let mut count = 0usize;
    let mut lists = 0usize;
    while let Some(_chain_id) = fields.next() {
        let _value = fields.next();
        let assets = fields.next().map_or(0, |list| items(list).count() / 4);
        let hashes = fields.next().map_or(0, |list| items(list).count());
        count = count.saturating_add(1);
        lists = lists
            .saturating_add(grown_list_memory(assets, size_of::<AssetDiff>()))
            .saturating_add(grown_list_memory(hashes, size_of::<H256>()));
    }
    grown_list_memory(count, size_of::<BalanceDiff>()).saturating_add(lists)
}

impl RLPxMessage for BatchSealed {
    const CODE: u8 = 0x1;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.batch.number)
            .encode_field(&self.batch.first_block)
            .encode_field(&self.batch.last_block)
            .encode_field(&self.batch.state_root)
            .encode_field(&self.batch.l1_in_messages_rolling_hash)
            .encode_field(&self.batch.l2_in_message_rolling_hashes)
            .encode_field(&self.batch.non_privileged_transactions)
            .encode_field(&self.batch.l1_out_message_hashes)
            .encode_field(&self.batch.blobs_bundle.blobs)
            .encode_field(&self.batch.blobs_bundle.commitments)
            .encode_field(&self.batch.blobs_bundle.proofs)
            .encode_field(&self.signature)
            .encode_field(&self.batch.balance_diffs)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (batch_number, decoder) = decoder.decode_field("batch_number")?;
        let (first_block, decoder) = decoder.decode_field("first_block")?;
        let (last_block, decoder) = decoder.decode_field("last_block")?;
        let (state_root, decoder) = decoder.decode_field("state_root")?;
        let (l1_in_messages_rolling_hash, decoder) =
            decoder.decode_field("l1_in_messages_rolling_hash")?;
        let (l2_in_message_rolling_hashes, decoder) =
            decoder.decode_field("l2_in_message_rolling_hashes")?;
        let (non_privileged_transactions, decoder) =
            decoder.decode_field("non_privileged_transactions")?;
        let (l1_out_message_hashes, decoder) = decoder.decode_field("l1_out_message_hashes")?;
        let (blobs, decoder) = decoder.decode_field("blobs")?;
        let (commitments, decoder) = decoder.decode_field("commitments")?;
        let (proofs, decoder) = decoder.decode_field("proofs")?;
        // The L1 transactions other releases send here, see [`BatchSealed::new`].
        let (_commit_tx, decoder) = decoder.decode_optional_field::<H256>();
        let (_verify_tx, decoder) = decoder.decode_optional_field::<H256>();
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (balance_diffs, decoder) = decode_balance_diffs(decoder)?;
        decoder.finish()?;

        let batch = Batch {
            number: batch_number,
            first_block,
            last_block,
            // The message doesn't have it, and our own block at that height can be another one.
            last_block_hash: None,
            state_root,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            l1_out_message_hashes,
            non_privileged_transactions,
            blobs_bundle: BlobsBundle {
                blobs,
                commitments,
                proofs,
                version: 0,
            },
            commit_tx: None,
            verify_tx: None,
            balance_diffs,
        };
        Ok(BatchSealed::new(batch, signature))
    }
}
#[derive(Debug, Clone)]
pub enum L2Message {
    BatchSealed(BatchSealed),
    NewBlock(NewBlock),
}

// I don't really like doing ad-hoc 'from' implementations,
// but this makes creating messages for the L2 variants
// less verbose, if we ever end up with too many variants,
// we could check into a more definitive solution (derive_more, strum, etc.).
impl From<BatchSealed> for crate::rlpx::message::Message {
    fn from(value: BatchSealed) -> Self {
        L2Message::BatchSealed(value).into()
    }
}

impl From<NewBlock> for crate::rlpx::message::Message {
    fn from(value: NewBlock) -> Self {
        L2Message::NewBlock(value).into()
    }
}

impl From<L2Message> for crate::rlpx::message::Message {
    fn from(value: L2Message) -> Self {
        Message::L2(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::utils::test_rlp::list;
    use ethrex_common::types::{
        BYTES_PER_BLOB, BlockBody, FrameSignature, FrameTransaction, LegacyTransaction, Transaction,
    };

    fn batch_with_blob() -> Batch {
        Batch {
            blobs_bundle: BlobsBundle {
                blobs: vec![[0; BYTES_PER_BLOB]],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The transactions of a block are measured before they are decoded, so also before its
    /// signature is checked.
    #[test]
    fn a_block_that_takes_too_much_memory_is_refused() {
        let message = |signatures| {
            let transaction = Transaction::FrameTransaction(FrameTransaction {
                signatures: vec![FrameSignature::default(); signatures],
                ..Default::default()
            });
            let body = BlockBody {
                transactions: vec![transaction],
                ..Default::default()
            };
            let mut encoded = vec![];
            NewBlock {
                block: Arc::new(Block::new(BlockHeader::default(), body)),
                signature: Signature::default(),
                fee_config: FeeConfig::default(),
            }
            .encode(&mut encoded)
            .unwrap();
            encoded
        };
        let accepted = NewBlock::decode(&message(1_000)).unwrap();
        assert_eq!(accepted.block.body.transactions.len(), 1);
        let error = NewBlock::decode(&message(2_000_000)).unwrap_err();
        assert!(error.to_string().contains("over the maximum"), "{error}");
    }

    /// The message of an empty batch with the encoded list `balance_diffs`.
    fn batch_with_balance_diffs(balance_diffs: &[u8]) -> Vec<u8> {
        let mut encoded = vec![];
        BatchSealed::new(Batch::default(), Signature::default())
            .encode(&mut encoded)
            .unwrap();
        let encoded = snappy_decompress(&encoded).unwrap();
        let (_, fields, _) = ethrex_rlp::decode::decode_rlp_item(&encoded).unwrap();
        // The balance diffs are the last field.
        let fields = fields.strip_suffix(&[0xc0]).unwrap();
        snappy_compress(list(&[fields, balance_diffs])).unwrap()
    }

    /// The balance diffs of a batch are measured before they are decoded, so also before its
    /// signature is checked. The last field here is not a chain id, which tells a message refused
    /// before they are decoded from one refused after.
    #[test]
    fn a_batch_whose_balance_diffs_take_too_much_memory_is_refused() {
        let empty = BalanceDiff::default().encode_to_vec();
        assert_eq!(empty, [0x80, 0x80, 0xc0, 0xc0]);
        // The most a list with room for a power of two of them may have in 64 MiB.
        let most = 1 << 19;
        let accepted = batch_with_balance_diffs(&list(&[&empty.repeat(most)]));
        let accepted = BatchSealed::decode(&accepted).unwrap();
        assert_eq!(accepted.batch.balance_diffs.len(), most);
        // The last fills a message of 16 MiB.
        for count in [most + 1, 4_190_000] {
            let refused = batch_with_balance_diffs(&list(&[&empty.repeat(count), &[0xc0]]));
            let error = BatchSealed::decode(&refused).unwrap_err().to_string();
            assert!(error.contains("over the maximum"), "{count}: {error}");
        }
    }

    /// The measure is what the balance diffs take, with the messages and assets in them.
    #[test]
    fn balance_diffs_take_what_was_measured() {
        let diff = |assets, hashes| BalanceDiff {
            value_per_token: vec![AssetDiff::default(); assets],
            message_hashes: vec![H256::zero(); hashes],
            ..Default::default()
        };
        let diffs = [(0, 0), (1, 0), (0, 1), (5, 9), (4, 4)].map(|(a, h)| diff(a, h));
        let encoded = diffs.to_vec().encode_to_vec();
        let decoded = BatchSealed::decode(&batch_with_balance_diffs(&encoded)).unwrap();
        let decoded = &decoded.batch.balance_diffs;
        assert_eq!(decoded.encode_to_vec(), encoded);
        let lists = decoded.iter().map(|diff| {
            diff.value_per_token.capacity() * size_of::<AssetDiff>()
                + diff.message_hashes.capacity() * size_of::<H256>()
        });
        let held = decoded.capacity() * size_of::<BalanceDiff>() + lists.sum::<usize>();
        assert_eq!(balance_diffs_memory(&encoded), held);
    }

    /// Otherwise a relay could fill the queue of its peers with batches it made larger.
    #[test]
    fn unsigned_blob_data_is_not_kept() {
        let honest = BatchSealed::new(batch_with_blob(), Signature::default());
        let mut batch = batch_with_blob();
        batch.blobs_bundle.commitments = vec![[1; 48]; 1000];
        batch.blobs_bundle.proofs = vec![[1; 48]; 1000];
        // As a peer sends it, without going through `BatchSealed::new`.
        let inflated = BatchSealed {
            batch: Arc::new(batch),
            signature: Signature::default(),
        };
        let mut encoded = vec![];
        inflated.encode(&mut encoded).unwrap();

        let received = BatchSealed::decode(&encoded).unwrap();
        assert!(received.batch.blobs_bundle.commitments.is_empty());
        assert!(received.batch.blobs_bundle.proofs.is_empty());
        assert_eq!(
            received.batch.blobs_bundle.blobs,
            honest.batch.blobs_bundle.blobs
        );
        assert_eq!(received.size(), honest.size());
    }

    #[test]
    fn the_size_of_a_message_grows_with_its_contents() {
        let msg = BatchSealed::new(batch_with_blob(), Signature::default());
        assert!(msg.size() > BYTES_PER_BLOB);

        let transaction = Transaction::LegacyTransaction(LegacyTransaction {
            data: vec![1; 1000].into(),
            ..Default::default()
        });
        let body = BlockBody {
            transactions: vec![transaction],
            ..Default::default()
        };
        let msg = NewBlock {
            block: Arc::new(Block::new(BlockHeader::default(), body)),
            signature: Signature::default(),
            fee_config: FeeConfig::default(),
        };
        assert!(msg.size() > 1000);
    }
}
