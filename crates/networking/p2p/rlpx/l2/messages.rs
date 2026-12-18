use crate::rlpx::{
    message::{Message, RLPxMessage},
    utils::{snappy_compress, snappy_decompress},
};
use bytes::{BufMut, Bytes};
use ethrex_common::utils::keccak;
use ethrex_common::{
    H256, Signature,
    types::{Block, BlockHeader, batch::Batch, fee_config::FeeConfig},
};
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
        let (block, decoder) = decoder.decode_field("block")?;
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (fee_config_bytes, decoder): (Vec<u8>, _) = decoder.decode_field("fee_config")?;
        decoder.finish()?;
        let (_, fee_config) = FeeConfig::decode(&fee_config_bytes)
            .map_err(|e| RLPDecodeError::Custom(format!("fee_config decode: {e}")))?;
        Ok(NewBlock {
            block: Arc::new(block),
            signature,
            fee_config,
        })
    }
}

#[derive(Debug, Clone)]
pub struct BatchSealed {
    pub batch: Arc<Batch>,
    pub signature: Signature,
}

impl BatchSealed {
    pub fn new(batch: Batch, signature: Signature) -> Self {
        Self {
            batch: Arc::new(batch),
            signature,
        }
    }
}

/// The leading `0x19` keeps these preimages from ever being a valid Ethereum transaction, which
/// the same committer key also signs.
const NEW_BLOCK_DOMAIN: &[u8] = b"\x19ethrex-l2-new-block-v1";
const BATCH_SEALED_DOMAIN: &[u8] = b"\x19ethrex-l2-batch-sealed-v1";

pub fn new_block_signing_preimage(header: &BlockHeader, fee_config: &FeeConfig) -> Bytes {
    let mut preimage = NEW_BLOCK_DOMAIN.to_vec();
    preimage.extend_from_slice(header.hash().as_bytes());
    preimage.extend_from_slice(&fee_config.to_vec());
    preimage.into()
}

pub fn new_block_hash(header: &BlockHeader, fee_config: &FeeConfig) -> H256 {
    keccak(new_block_signing_preimage(header, fee_config))
}

/// Commits to large fields by hash, so a remote signer never receives blobs. Leaves out
/// `commit_tx` and `verify_tx`, which are set after the batch is sealed.
pub fn batch_signing_preimage(batch: &Batch) -> Bytes {
    let mut preimage = BATCH_SEALED_DOMAIN.to_vec();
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
    preimage.extend_from_slice(keccak(batch.blobs_bundle.commitments.encode_to_vec()).as_bytes());
    preimage.extend_from_slice(keccak(batch.blobs_bundle.proofs.encode_to_vec()).as_bytes());
    preimage.extend_from_slice(keccak(batch.balance_diffs.encode_to_vec()).as_bytes());
    preimage.into()
}

pub fn batch_hash(batch: &Batch) -> H256 {
    keccak(batch_signing_preimage(batch))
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
            .encode_optional_field(&self.batch.commit_tx)
            .encode_optional_field(&self.batch.verify_tx)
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
        let (commit_tx, decoder) = decoder.decode_optional_field();
        let (verify_tx, decoder) = decoder.decode_optional_field();
        let (signature, decoder) = decoder.decode_field("signature")?;
        let (balance_diffs, decoder) = decoder.decode_field("balance_diffs")?;
        decoder.finish()?;

        let batch = Batch {
            number: batch_number,
            first_block,
            last_block,
            state_root,
            l1_in_messages_rolling_hash,
            l2_in_message_rolling_hashes,
            l1_out_message_hashes,
            non_privileged_transactions,
            blobs_bundle: ethrex_common::types::blobs_bundle::BlobsBundle {
                blobs,
                commitments,
                proofs,
                version: 0,
            },
            commit_tx,
            verify_tx,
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
