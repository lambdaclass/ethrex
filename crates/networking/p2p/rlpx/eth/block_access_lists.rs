use crate::rlpx::{
    message::RLPxMessage,
    snap::count_bounded_rlp_items,
    utils::{decode_leading_hashes, snappy_compress, snappy_decompress},
};
use bytes::BufMut;
use ethrex_common::types::BlockHash;
use ethrex_common::types::block_access_list::{BalDecodeBudget, BlockAccessList};
use ethrex_rlp::{
    encode::RLPEncode,
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};

/// Maximum number of BALs to serve per request (same as block bodies limit in geth).
pub const BLOCK_ACCESS_LIST_LIMIT: usize = 1024;

/// Memory that decoding the block access lists of one response may take, in eth/71 and snap/2.
///
/// Both protocols recommend at most 2 MiB of lists in a response, and a valid list takes less
/// than 28 times its encoded size: slots are in ascending order, so an account has at most 128
/// storage reads of one byte. Nothing holds a peer to either, and a 16 MiB message of one-byte
/// reads would take 512 MiB.
pub(crate) const MAX_BAL_RESPONSE_MEMORY: usize = 64 * 1024 * 1024;

/// Wrapper for optional BAL in eth/71 protocol messages.
///
/// Per EIP-8159 §"BlockAccessLists (0x13)": "The RLP empty string (`0x80`)
/// is returned for blocks where the BAL is unavailable." An empty list
/// (`0xc0`) is a valid BAL encoding (block with no state changes), so the
/// empty string is the only sentinel that can never alias a real BAL.
/// `Some(bal)` is encoded as the BAL's normal RLP list encoding.
///
/// INVARIANT: `BlockAccessList` always encodes as an RLP list (first byte is
/// `0xc0` or greater), so `0x80` is unambiguously the `None` sentinel; keep
/// this true if `BlockAccessList`'s encoding is ever refactored.
///
/// Public so the byte-level sentinel encoding can be asserted from the test
/// crate (`test/tests/p2p/rlpx/block_access_lists_tests.rs`); message-level
/// roundtrips run the bytes through snappy and can't see the raw `0x80`.
#[derive(Debug, Clone)]
pub struct OptionalBal(pub Option<BlockAccessList>);

impl RLPEncode for OptionalBal {
    fn encode(&self, buf: &mut dyn BufMut) {
        match &self.0 {
            None => buf.put_u8(0x80),
            Some(bal) => bal.encode(buf),
        }
    }

    fn length(&self) -> usize {
        match &self.0 {
            None => 1, // empty string = 0x80 per EIP-8159
            Some(bal) => bal.length(),
        }
    }
}

/// Borrowing counterpart of [`OptionalBal`], so a response is encoded straight from the
/// entries it holds instead of from a deep copy of every block access list.
struct OptionalBalRef<'a>(&'a Option<BlockAccessList>);

impl RLPEncode for OptionalBalRef<'_> {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self.0 {
            None => buf.put_u8(0x80),
            Some(bal) => bal.encode(buf),
        }
    }

    fn length(&self) -> usize {
        match self.0 {
            None => 1,
            Some(bal) => bal.length(),
        }
    }
}

/// Decodes the next field as the block access lists of a response, at most `max_lists` of them
/// and within [`MAX_BAL_RESPONSE_MEMORY`] all together. An entry is encoded as [`OptionalBal`]
/// does, in eth/71 and in snap/2.
///
/// The entries are counted before any is decoded, so a response with too many is refused for
/// that, whatever its first ones hold. The `Vec` they go in counts towards the memory too.
pub(crate) fn decode_optional_bals<'a>(
    decoder: Decoder<'a>,
    field_name: &str,
    max_lists: usize,
) -> Result<(Vec<Option<BlockAccessList>>, Decoder<'a>), RLPDecodeError> {
    let (list, rest) = decoder.get_encoded_item_ref()?;
    let count = count_bounded_rlp_items(list, field_name, max_lists)?;
    let mut budget = BalDecodeBudget::new(MAX_BAL_RESPONSE_MEMORY);
    let mut bals = budget.vec_with_room_for(count)?;
    let mut entries = Decoder::new(list)?;
    while !entries.is_done() {
        let (entry, next) = entries.get_encoded_item_ref()?;
        bals.push(if entry == [0x80] {
            None
        } else {
            let (bal, _) = BlockAccessList::decode_within(entry, &mut budget)?;
            Some(bal)
        });
        entries = next;
    }
    Ok((bals, rest))
}

// https://eips.ethereum.org/EIPS/eip-8159 (eth/71 BAL exchange)
#[derive(Debug, Clone)]
pub struct GetBlockAccessLists {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_hashes: Vec<BlockHash>,
}

impl GetBlockAccessLists {
    pub fn new(id: u64, block_hashes: Vec<BlockHash>) -> Self {
        Self { id, block_hashes }
    }
}

impl RLPxMessage for GetBlockAccessLists {
    const CODE: u8 = 0x12;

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
        // A request may name more hashes than one answer serves; the rest go unanswered.
        let (block_hashes, decoder) =
            decode_leading_hashes(decoder, "blockHashes", BLOCK_ACCESS_LIST_LIMIT)?;
        // Nothing follows the request.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self::new(id, block_hashes))
    }
}

// https://eips.ethereum.org/EIPS/eip-8159 (eth/71 BAL exchange)
#[derive(Debug, Clone)]
pub struct BlockAccessLists {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    /// One entry per requested block hash. `None` means the BAL is unavailable for that block.
    pub block_access_lists: Vec<Option<BlockAccessList>>,
}

impl BlockAccessLists {
    pub fn new(id: u64, block_access_lists: Vec<Option<BlockAccessList>>) -> Self {
        Self {
            id,
            block_access_lists,
        }
    }
}

impl RLPxMessage for BlockAccessLists {
    const CODE: u8 = 0x13;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        let bals: Vec<OptionalBalRef<'_>> =
            self.block_access_lists.iter().map(OptionalBalRef).collect();
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&bals)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        // One entry per requested hash, and no request names more than
        // BLOCK_ACCESS_LIST_LIMIT of them.
        let (block_access_lists, decoder) =
            decode_optional_bals(decoder, "blockAccessLists", BLOCK_ACCESS_LIST_LIMIT)?;
        // Nothing follows the response.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self::new(id, block_access_lists))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::snap::Snap2BlockAccessLists;
    use ethereum_types::{Address, U256};
    use ethrex_common::types::block_access_list::{AccountChanges, BalanceChange};

    fn sample_bal() -> BlockAccessList {
        let account = AccountChanges::new(Address::from_low_u64_be(1))
            .with_balance_changes(vec![BalanceChange::new(0, 100.into())]);
        BlockAccessList::from_accounts(vec![account])
    }

    #[test]
    fn get_block_access_lists_empty() {
        let msg = GetBlockAccessLists::new(42, vec![]);
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = GetBlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 42);
        assert!(decoded.block_hashes.is_empty());
    }

    #[test]
    fn get_block_access_lists_roundtrip() {
        let hashes = vec![BlockHash::from([1; 32]), BlockHash::from([2; 32])];
        let msg = GetBlockAccessLists::new(7, hashes.clone());
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = GetBlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 7);
        assert_eq!(decoded.block_hashes, hashes);
    }

    #[test]
    fn block_access_lists_empty() {
        let msg = BlockAccessLists::new(1, vec![]);
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = BlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 1);
        assert!(decoded.block_access_lists.is_empty());
    }

    #[test]
    fn block_access_lists_all_none() {
        let msg = BlockAccessLists::new(5, vec![None, None, None]);
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = BlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 5);
        assert_eq!(decoded.block_access_lists, vec![None, None, None]);
    }

    #[test]
    fn block_access_lists_mixed() {
        let bal = sample_bal();
        let bals = vec![Some(bal.clone()), None, Some(bal)];
        let msg = BlockAccessLists::new(99, bals.clone());
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = BlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 99);
        assert_eq!(decoded.block_access_lists, bals);
    }

    #[test]
    fn block_access_lists_all_some() {
        let bal = sample_bal();
        let bals = vec![Some(bal.clone()), Some(bal)];
        let msg = BlockAccessLists::new(10, bals.clone());
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = BlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.id, 10);
        assert_eq!(decoded.block_access_lists, bals);
    }

    /// The RLP list `encode` writes, compressed as a frame body is.
    fn frame(encode: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut rlp = Vec::new();
        encode(&mut rlp);
        snappy_compress(rlp).unwrap()
    }

    /// `count` hashes, all different.
    fn hashes(count: u64) -> Vec<BlockHash> {
        (0..count).map(BlockHash::from_low_u64_be).collect()
    }

    #[test]
    fn block_access_list_messages_refuse_a_trailing_field() {
        let request = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf)
                    .encode_field(&1u64)
                    .encode_field(&hashes(2));
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(GetBlockAccessLists::decode(&request(None)).is_ok());
        assert!(GetBlockAccessLists::decode(&request(Some(0))).is_err());

        let bals = vec![OptionalBal(Some(sample_bal())), OptionalBal(None)];
        let response = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf).encode_field(&1u64).encode_field(&bals);
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(BlockAccessLists::decode(&response(None)).is_ok());
        assert!(BlockAccessLists::decode(&response(Some(0))).is_err());
    }

    /// The frame body of `message` with `byte` appended after its RLP list.
    fn with_trailing_byte(message: &impl RLPxMessage, byte: u8) -> Vec<u8> {
        let mut body = Vec::new();
        message.encode(&mut body).unwrap();
        let mut rlp = snappy_decompress(&body).unwrap();
        rlp.push(byte);
        snappy_compress(rlp).unwrap()
    }

    #[test]
    fn block_access_list_messages_refuse_bytes_after_the_message() {
        let request = GetBlockAccessLists::new(1, hashes(2));
        let response = BlockAccessLists::new(1, vec![Some(sample_bal()), None]);
        for byte in [0x00, 0x80, 0xc0] {
            assert_eq!(
                GetBlockAccessLists::decode(&with_trailing_byte(&request, byte)).unwrap_err(),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
            assert_eq!(
                BlockAccessLists::decode(&with_trailing_byte(&response, byte)).unwrap_err(),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
        }
    }

    /// A request for more hashes than one answer serves is answered in part, so it decodes to
    /// the hashes that the answer covers, in order, without holding the rest.
    #[test]
    fn a_request_past_the_limit_keeps_the_hashes_served() {
        let encoded = |count: usize| {
            let mut buf = Vec::new();
            GetBlockAccessLists::new(7, hashes(count as u64))
                .encode(&mut buf)
                .unwrap();
            GetBlockAccessLists::decode(&buf).unwrap()
        };
        let served = hashes(BLOCK_ACCESS_LIST_LIMIT as u64);
        for count in [
            BLOCK_ACCESS_LIST_LIMIT,
            BLOCK_ACCESS_LIST_LIMIT + 1,
            // Close to what a 16 MiB message holds.
            500_000,
        ] {
            let request = encoded(count);
            assert_eq!(request.id, 7);
            assert_eq!(request.block_hashes, served, "{count} hashes");
            assert!(request.block_hashes.capacity() <= 2 * BLOCK_ACCESS_LIST_LIMIT);
        }
        let below = BLOCK_ACCESS_LIST_LIMIT - 1;
        assert_eq!(encoded(below).block_hashes, hashes(below as u64));
    }

    #[test]
    fn a_response_with_more_entries_than_any_request_is_refused() {
        let encoded = |count| {
            let mut buf = Vec::new();
            BlockAccessLists::new(1, vec![None; count])
                .encode(&mut buf)
                .unwrap();
            buf
        };
        assert!(BlockAccessLists::decode(&encoded(BLOCK_ACCESS_LIST_LIMIT)).is_ok());
        assert!(BlockAccessLists::decode(&encoded(BLOCK_ACCESS_LIST_LIMIT + 1)).is_err());
    }

    /// A frame of under 1 MiB that decompresses to almost 16 MiB of `0x80` entries, each an
    /// unavailable BAL, is refused at the limit instead of being decoded into millions of
    /// entries (over 380 MiB).
    #[test]
    fn a_flood_of_unavailable_entries_is_refused_before_it_is_decoded() {
        let entries = 16_000_000;
        let flood = frame(|buf| {
            let sentinels = vec![0x80u8; entries];
            let mut list = Vec::new();
            ethrex_rlp::encode::encode_length(sentinels.len(), &mut list);
            list.extend_from_slice(&sentinels);
            Encoder::new(buf)
                .encode_field(&1u64)
                .encode_raw(&list)
                .finish();
        });
        assert!(flood.len() < 1 << 20, "{} bytes", flood.len());
        let err = BlockAccessLists::decode(&flood).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("exceeded maximum {BLOCK_ACCESS_LIST_LIMIT}")),
            "{err}"
        );
    }

    /// The encoding of a block access list with one account that reads `slots` slots, all of them
    /// slot 1: one byte each here, and 32 each once decoded.
    fn bal_of_short_reads(slots: usize) -> Vec<u8> {
        let list = |payload: Vec<u8>| {
            let mut list = Vec::new();
            ethrex_rlp::encode::encode_length(payload.len(), &mut list);
            list.extend(payload);
            list
        };
        let mut account = Address::zero().encode_to_vec();
        account.push(0xc0);
        account.extend(list(vec![0x01; slots]));
        account.extend([0xc0; 3]);
        list(list(account))
    }

    /// What decoding a response with the lists encoded in `bals` gives, in eth/71 and in snap/2.
    fn decode_in_both_protocols(
        bals: &[Vec<u8>],
    ) -> [Result<Vec<Option<BlockAccessList>>, RLPDecodeError>; 2] {
        let body = frame(|buf| {
            let mut lists = Vec::new();
            Encoder::new(&mut lists).encode_raw(&bals.concat()).finish();
            Encoder::new(buf)
                .encode_field(&1u64)
                .encode_raw(&lists)
                .finish();
        });
        [
            BlockAccessLists::decode(&body).map(|response| response.block_access_lists),
            Snap2BlockAccessLists::decode(&body).map(|response| response.bals),
        ]
    }

    /// A frame of under 1 MiB holds 16 million storage reads of one byte, which take 512 MiB
    /// once decoded. It is refused, in one list or spread over as many as a response may have,
    /// each of them small.
    #[test]
    fn a_flood_of_short_storage_reads_is_refused_by_the_memory_it_takes() {
        const READS: usize = 16_000_000;
        let one_list = [bal_of_short_reads(READS)];
        let many_lists =
            vec![bal_of_short_reads(READS / BLOCK_ACCESS_LIST_LIMIT); BLOCK_ACCESS_LIST_LIMIT];
        for bals in [&one_list[..], &many_lists] {
            for result in decode_in_both_protocols(bals) {
                let error = result.expect_err("the flood is refused").to_string();
                assert!(error.contains("memory allowed"), "{error}");
            }
        }

        // The limit is on the response, not on each list: a quarter of them takes 128 MiB, still
        // too much, and a tenth fits.
        for (lists, fits) in [
            (BLOCK_ACCESS_LIST_LIMIT / 4, false),
            (BLOCK_ACCESS_LIST_LIMIT / 10, true),
        ] {
            for result in decode_in_both_protocols(&many_lists[..lists]) {
                assert_eq!(result.is_ok(), fits, "{lists} lists");
            }
        }
    }

    /// A response with more entries than a request may name is refused for that before any entry is
    /// decoded: neither a first one over the memory allowed nor one that is no block access list
    /// gets to be the reason.
    #[test]
    fn entries_past_the_limit_are_refused_before_the_first_is_decoded() {
        let over_the_memory = bal_of_short_reads(MAX_BAL_RESPONSE_MEMORY / size_of::<U256>());
        let malformed = vec![0xc1, 0x01];
        for (first, reason) in [
            (over_the_memory, "memory allowed"),
            (malformed, "UnexpectedString"),
        ] {
            let mut bals = vec![vec![0x80]; BLOCK_ACCESS_LIST_LIMIT];
            bals[0] = first;
            for result in decode_in_both_protocols(&bals) {
                let error = result.expect_err("a bad first entry").to_string();
                assert!(error.contains(reason), "{error}");
            }
            bals.push(vec![0x80]);
            for result in decode_in_both_protocols(&bals) {
                let error = result.expect_err("an entry too many").to_string();
                assert!(
                    error.contains(&format!("exceeded maximum {BLOCK_ACCESS_LIST_LIMIT}")),
                    "{error}"
                );
            }
        }
    }

    /// The `Vec` of the entries is paid for as what they hold is, and allocated at its exact size:
    /// one list has the memory that the entries around it leave, and not a slot more.
    #[test]
    fn the_entries_themselves_count_towards_the_memory() {
        // Not a power of two, which a `Vec` that grows would end at too.
        const ENTRIES: usize = BLOCK_ACCESS_LIST_LIMIT - 1;
        let entries = ENTRIES * size_of::<Option<BlockAccessList>>();
        let slots =
            (MAX_BAL_RESPONSE_MEMORY - entries - size_of::<AccountChanges>()) / size_of::<U256>();
        for (slots, fits) in [(slots, true), (slots + 1, false)] {
            let mut bals = vec![vec![0x80]; ENTRIES];
            bals[0] = bal_of_short_reads(slots);
            for result in decode_in_both_protocols(&bals) {
                assert_eq!(result.is_ok(), fits, "{slots} slots");
                if let Ok(decoded) = result {
                    assert_eq!(decoded.len(), ENTRIES);
                    assert_eq!(decoded.capacity(), ENTRIES);
                }
            }
        }
    }

    /// A response at the 2 MiB that both protocols recommend decodes even if its lists are valid
    /// ones that take the most memory for their size: accounts that read the 128 slots encoded in
    /// one byte. So does one large list of ordinary slots.
    #[test]
    fn valid_responses_fit_in_the_memory_allowed() {
        const SOFT_LIMIT: usize = 2 * 1024 * 1024;
        let account = |number: u64, slots: Vec<U256>| {
            AccountChanges::new(Address::from_low_u64_be(number)).with_storage_reads(slots)
        };
        let dense = BlockAccessList::from_accounts(
            (0..100)
                .map(|number| account(number, (0..128).map(U256::from).collect()))
                .collect(),
        );
        assert!(dense.validate_ordering().is_ok());
        let encoded = dense.encode_to_vec();
        let lists = SOFT_LIMIT.div_ceil(encoded.len());
        for result in decode_in_both_protocols(&vec![encoded; lists]) {
            assert_eq!(
                result.expect("a valid response"),
                vec![Some(dense.clone()); lists]
            );
        }

        // As many slots as a block of 1 billion gas can read.
        let large = BlockAccessList::from_accounts(vec![account(
            1,
            (0..500_000u64)
                .map(|slot| U256::from(slot) << 200)
                .collect(),
        )]);
        for result in decode_in_both_protocols(&[large.encode_to_vec()]) {
            assert_eq!(result.expect("a valid response"), vec![Some(large.clone())]);
        }
    }

    /// Simulates the server-side truncation logic: when a peer requests more
    /// than BLOCK_ACCESS_LIST_LIMIT hashes, the response is capped.
    #[test]
    fn response_truncated_at_limit() {
        let request_count = BLOCK_ACCESS_LIST_LIMIT + 100;
        let hashes: Vec<BlockHash> = (0..request_count)
            .map(|i| {
                let mut h = [0u8; 32];
                h[..8].copy_from_slice(&(i as u64).to_be_bytes());
                BlockHash::from(h)
            })
            .collect();

        // Reproduce the server-side loop (storage always returns None here)
        let mut block_access_lists: Vec<Option<BlockAccessList>> = Vec::new();
        for _hash in &hashes {
            block_access_lists.push(None);
            if block_access_lists.len() >= BLOCK_ACCESS_LIST_LIMIT {
                break;
            }
        }

        assert_eq!(block_access_lists.len(), BLOCK_ACCESS_LIST_LIMIT);

        // Verify the truncated response roundtrips correctly
        let msg = BlockAccessLists::new(1, block_access_lists);
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        let decoded = BlockAccessLists::decode(&buf).unwrap();
        assert_eq!(decoded.block_access_lists.len(), BLOCK_ACCESS_LIST_LIMIT);
    }
}
