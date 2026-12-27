pub use super::eth68::receipts::Receipts68;
pub use super::eth69::receipts::Receipts69;
pub use super::eth70::receipts::{GetReceipts70, Receipts70, SOFT_RESPONSE_LIMIT};

/// Type alias: eth/68 and eth/69 share the same GetReceipts wire format.
pub type GetReceipts68 = GetReceipts;
pub type GetReceipts69 = GetReceipts;
use crate::rlpx::{
    message::RLPxMessage,
    utils::{decode_leading_hashes, finish_exact, snappy_compress, snappy_decompress},
};

use bytes::BufMut;
use ethrex_common::types::BlockHash;
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};

/// Most block receipt lists accepted in a `Receipts` message: as many blocks as a request of any
/// `eth` version is served for, and more than any request sent names. An empty list takes one byte
/// in the message and a whole `Vec` once decoded, so a longer message is refused before its lists
/// are decoded.
pub const MAX_RECEIPTS_BLOCK_LISTS: usize = 256;

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getreceipts-0x0f
#[derive(Debug, Clone)]
pub struct GetReceipts {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_hashes: Vec<BlockHash>,
}

impl GetReceipts {
    pub fn new(id: u64, block_hashes: Vec<BlockHash>) -> Self {
        Self { block_hashes, id }
    }
}

impl RLPxMessage for GetReceipts {
    const CODE: u8 = 0x0F;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.block_hashes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        // A request may name more blocks than one answer serves; the rest go unanswered.
        let (block_hashes, decoder) =
            decode_leading_hashes(decoder, "blockHashes", MAX_RECEIPTS_BLOCK_LISTS)?;
        finish_exact(decoder)?;

        Ok(Self::new(id, block_hashes))
    }
}
