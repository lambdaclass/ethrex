use crate::rlpx::error::PeerConnectionError;
use crate::rlpx::{
    eth::status::announced_earliest_block,
    message::RLPxMessage,
    utils::{snappy_compress, snappy_decompress},
};
use bytes::BufMut;
use ethrex_common::types::BlockHash;
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::{Store, error::StoreError};

#[derive(Debug, Clone)]
pub struct BlockRangeUpdate {
    pub earliest_block: u64,
    pub latest_block: u64,
    pub latest_block_hash: BlockHash,
}

impl BlockRangeUpdate {
    pub async fn new(storage: &Store) -> Result<Self, PeerConnectionError> {
        // See StatusDataPost68::new — this is the ongoing half of the same
        // advertisement, so it must track the earliest block as it moves, and cap it at
        // the latest block the same way. Real backend errors fail; only an earliest block
        // that was never set counts as genesis.
        let latest_block = storage.get_latest_block_number()?;
        let earliest_block = match announced_earliest_block(storage, latest_block).await {
            Ok(number) => number,
            Err(PeerConnectionError::StoreError(StoreError::MissingEarliestBlockNumber)) => 0,
            Err(error) => return Err(error),
        };
        let block_header =
            storage
                .get_block_header(latest_block)?
                .ok_or(PeerConnectionError::NotFound(format!(
                    "Block {latest_block}"
                )))?;
        let latest_block_hash = block_header.hash();

        Ok(Self {
            earliest_block,
            latest_block,
            latest_block_hash,
        })
    }

    /// Validates an incoming BlockRangeUpdate from a peer
    pub fn validate(&self) -> Result<(), PeerConnectionError> {
        if self.earliest_block > self.latest_block || self.latest_block_hash.is_zero() {
            return Err(PeerConnectionError::InvalidBlockRangeUpdate);
        }
        Ok(())
    }
}

impl RLPxMessage for BlockRangeUpdate {
    const CODE: u8 = 0x11;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.earliest_block)
            .encode_field(&self.latest_block)
            .encode_field(&self.latest_block_hash)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (earliest_block, decoder): (u64, _) = decoder.decode_field("earliestBlock")?;
        let (latest_block, decoder): (u64, _) = decoder.decode_field("latestBlock")?;
        let (latest_block_hash, decoder): (BlockHash, _) = decoder.decode_field("latestHash")?;
        // Implementations must ignore any additional list elements
        let _padding = decoder.finish_unchecked();

        Ok(Self {
            earliest_block,
            latest_block,
            latest_block_hash,
        })
    }
}
