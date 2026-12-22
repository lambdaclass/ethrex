pub use super::eth68::receipts::Receipts68;
pub use super::eth69::receipts::Receipts69;
pub use super::eth70::receipts::{GetReceipts70, Receipts70, SOFT_RESPONSE_LIMIT};

/// Type alias: eth/68 and eth/69 share the same GetReceipts wire format.
pub type GetReceipts68 = GetReceipts;
pub type GetReceipts69 = GetReceipts;
use crate::rlpx::{
    message::RLPxMessage,
    utils::{snappy_compress, snappy_decompress},
};

use bytes::BufMut;
use ethrex_common::types::{BlockHash, Receipt};
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};

/// Refuses to encode a `Receipts` message, of any protocol version, that holds a frame
/// transaction's receipt without its payer or its per-frame receipts (see
/// [`Receipt::check_complete`]): it has no SSZ root, so the peer could not check it
/// against the block's receipts root.
pub(crate) fn check_receipts_complete(receipts: &[Vec<Receipt>]) -> Result<(), RLPEncodeError> {
    receipts
        .iter()
        .flatten()
        .try_for_each(Receipt::check_complete)
        .map_err(|error| RLPEncodeError::Custom(error.to_string()))
}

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
        let (block_hashes, _): (Vec<BlockHash>, _) = decoder.decode_field("blockHashes")?;

        Ok(Self::new(id, block_hashes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        Address,
        types::{FRAME_RECEIPT_STATUS_SUCCESS, FrameReceipt, TxType},
    };

    /// No version's `Receipts` message carries a frame transaction's receipt without its
    /// payer or its per-frame receipts: encoding it fails and writes nothing, whatever
    /// receipts are beside it. One whose payer is the zero address is sent, and the peer
    /// reads it back with its SSZ root.
    #[test]
    fn an_incomplete_frame_receipt_is_not_sent() {
        let complete = Receipt {
            tx_type: TxType::Frame,
            succeeded: true,
            cumulative_gas_used: 42_000,
            logs: vec![],
            payer: Some(Address::zero()),
            frame_receipts: Some(vec![FrameReceipt {
                status: FRAME_RECEIPT_STATUS_SUCCESS,
                gas_used: 21_000,
                state_gas_used: 0,
                logs: vec![],
            }]),
        };
        type Encoded = Result<Vec<u8>, RLPEncodeError>;
        fn encode(message: impl RLPxMessage) -> Encoded {
            let mut buf = Vec::new();
            let encoded = message.encode(&mut buf);
            assert!(encoded.is_ok() || buf.is_empty(), "a partial message");
            encoded.map(|()| buf)
        }
        type Encode = fn(Vec<Vec<Receipt>>) -> Encoded;
        let versions: [(&str, Encode); 3] = [
            ("eth/68", |receipts| encode(Receipts68::new(1, receipts))),
            ("eth/69", |receipts| encode(Receipts69::new(1, receipts))),
            ("eth/70", |receipts| {
                encode(Receipts70::new(1, false, receipts))
            }),
        ];
        for (version, encoded) in versions {
            for incomplete in [
                Receipt {
                    payer: None,
                    ..complete.clone()
                },
                Receipt {
                    frame_receipts: None,
                    ..complete.clone()
                },
            ] {
                let receipts = vec![vec![complete.clone()], vec![complete.clone(), incomplete]];
                assert!(encoded(receipts).is_err(), "{version}");
            }
            let sent = encoded(vec![vec![complete.clone()]]).expect("a complete receipt");
            let received = match version {
                "eth/68" => Receipts68::decode(&sent).unwrap().receipts,
                "eth/69" => Receipts69::decode(&sent).unwrap().receipts,
                _ => Receipts70::decode(&sent).unwrap().receipts,
            };
            assert_eq!(received, [[complete.clone()]], "{version}");
            assert!(received[0][0].frame_receipt_root().is_ok(), "{version}");
        }
    }
}
