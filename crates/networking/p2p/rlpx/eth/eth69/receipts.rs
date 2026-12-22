use crate::rlpx::{
    eth::receipts::MAX_RECEIPTS_BLOCK_LISTS,
    message::RLPxMessage,
    snap::decode_bounded_list,
    utils::{finish_exact, snappy_compress, snappy_decompress},
};
use bytes::BufMut;
use ethrex_common::types::Receipt;
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};

#[derive(Debug, Clone)]
pub struct Receipts69 {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub receipts: Vec<Vec<Receipt>>,
}

impl Receipts69 {
    pub fn new(id: u64, receipts: Vec<Vec<Receipt>>) -> Self {
        Self { receipts, id }
    }

    pub fn get_id(&self) -> u64 {
        self.id
    }
}

impl RLPxMessage for Receipts69 {
    const CODE: u8 = 0x10;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.receipts)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (receipts, decoder) =
            decode_bounded_list::<Vec<Receipt>>(decoder, "receipts", MAX_RECEIPTS_BLOCK_LISTS)?;
        finish_exact(decoder)?;

        Ok(Self::new(id, receipts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty receipt list takes one byte: a message is refused for holding one more of them
    /// than a request is answered with, and for holding as many as fit in it.
    #[test]
    fn a_message_with_too_many_block_lists_is_rejected() {
        let decode = |count: usize| {
            let mut receipts = Vec::new();
            ethrex_rlp::encode::encode_length(count, &mut receipts);
            receipts.resize(receipts.len() + count, 0xc0);
            let mut message = Vec::new();
            Encoder::new(&mut message)
                .encode_field(&7u64)
                .encode_raw(&receipts)
                .finish();
            Receipts69::decode(&snappy_compress(message).unwrap())
        };
        let accepted = decode(MAX_RECEIPTS_BLOCK_LISTS).unwrap();
        assert_eq!(accepted.receipts, vec![vec![]; MAX_RECEIPTS_BLOCK_LISTS]);
        for count in [MAX_RECEIPTS_BLOCK_LISTS + 1, 16_000_000] {
            let error = decode(count).unwrap_err().to_string();
            assert!(error.contains("exceeded maximum 256"), "{count}: {error}");
        }
    }
}
