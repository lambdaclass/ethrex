use crate::rlpx::{
    eth::receipts::MAX_RECEIPTS_BLOCK_LISTS,
    message::RLPxMessage,
    snap::decode_bounded_lists,
    utils::{MAX_MESSAGE_RECEIPTS, finish_exact, snappy_compress, snappy_decompress},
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
        let (receipts, decoder) = decode_bounded_lists::<Receipt>(
            decoder,
            "receipts",
            MAX_RECEIPTS_BLOCK_LISTS,
            MAX_MESSAGE_RECEIPTS,
        )?;
        finish_exact(decoder)?;

        Ok(Self::new(id, receipts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A receipt without logs takes 5 bytes in a message and 80 once decoded: a message with more
    /// of them in all of its blocks than any valid one has is refused by their number.
    #[test]
    fn a_message_with_too_many_receipts_is_rejected() {
        use crate::rlpx::utils::{MAX_MESSAGE_RECEIPTS, test_rlp};
        let receipt = Receipt::new(ethrex_common::types::TxType::Legacy, false, 0, vec![]);
        let receipt = ethrex_rlp::encode::RLPEncode::encode_to_vec(&receipt);
        let decode = |blocks: usize, receipts: usize| {
            let block = test_rlp::list_of(receipts, &receipt);
            Receipts69::decode(&test_rlp::message(&[&test_rlp::list_of(blocks, &block)]))
        };
        let accepted = decode(3, 1_000).unwrap().receipts;
        assert_eq!(
            accepted.iter().map(Vec::len).collect::<Vec<_>>(),
            [1_000; 3]
        );
        let error = decode(2, MAX_MESSAGE_RECEIPTS / 2 + 1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeded maximum"), "{error}");
    }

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
