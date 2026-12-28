use crate::{
    rlpx::{
        message::RLPxMessage,
        utils::{snappy_compress, snappy_decompress},
    },
    snap::constants::MAX_BLOCK_BODIES_TO_REQUEST,
};
use bytes::BufMut;
use ethrex_common::{
    H256,
    types::{
        BlockBody, BlockHash, BlockHeader, BlockNumber, Transaction, Withdrawal,
        compute_encoded_transactions_root, compute_withdrawals_root,
    },
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item, get_item_with_prefix},
    encode::{RLPEncode, list_length},
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::{Store, error::StoreError};
use tokio_util::sync::CancellationToken;
use tracing::{error, trace};

pub const HASH_FIRST_BYTE_DECODER: u8 = 160;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum HashOrNumber {
    Hash(BlockHash),
    Number(BlockNumber),
}

impl core::fmt::Display for HashOrNumber {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            HashOrNumber::Hash(hash) => write!(f, "{hash:#x}"),
            HashOrNumber::Number(number) => write!(f, "{number}"),
        }
    }
}

impl RLPEncode for HashOrNumber {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self {
            HashOrNumber::Hash(hash) => hash.encode(buf),
            HashOrNumber::Number(number) => number.encode(buf),
        }
    }

    fn length(&self) -> usize {
        match self {
            HashOrNumber::Hash(hash) => hash.length(),
            HashOrNumber::Number(number) => number.length(),
        }
    }
}

impl From<BlockHash> for HashOrNumber {
    fn from(value: BlockHash) -> Self {
        Self::Hash(value)
    }
}

impl RLPDecode for HashOrNumber {
    fn decode_unfinished(buf: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let first_byte = buf.first().ok_or(RLPDecodeError::InvalidLength)?;
        // https://ethereum.org/en/developers/docs/data-structures-and-encoding/rlp/
        // hashes are 32 bytes long, so they enter in the 0-55 bytes range for rlp. This means the first byte
        // is the value 0x80 + len, where len = 32 (0x20). so we get the result of 0xa0 which is 160 in decimal
        if *first_byte == HASH_FIRST_BYTE_DECODER {
            let (hash, rest) = BlockHash::decode_unfinished(buf)?;
            return Ok((Self::Hash(hash), rest));
        }

        let (number, rest) = u64::decode_unfinished(buf)?;
        Ok((Self::Number(number), rest))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getblockheaders-0x03
#[derive(Debug, Clone)]
pub struct GetBlockHeaders {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub startblock: HashOrNumber,
    pub limit: u64,
    pub skip: u64,
    pub reverse: bool,
}

// Limit taken from here: https://github.com/ethereum/go-ethereum/blob/20bf543a64d7c2a590b18a1e1d907cae65707013/eth/protocols/eth/handler.go#L40
pub const BLOCK_HEADER_LIMIT: u64 = 1024;

impl GetBlockHeaders {
    pub fn new(id: u64, startblock: HashOrNumber, limit: u64, skip: u64, reverse: bool) -> Self {
        Self {
            id,
            startblock,
            limit,
            skip,
            reverse,
        }
    }

    /// The block number after `number` in this request, or `None` once the walk leaves
    /// `0..=u64::MAX`. `skip` and `startblock` come from the peer, so neither the step
    /// (`skip + 1`) nor the next number may overflow: a wrapped step of 0 would repeat
    /// the same header up to the limit, and debug builds would panic.
    pub fn next_number(&self, number: BlockNumber) -> Option<BlockNumber> {
        let step = self.skip.checked_add(1)?;
        if self.reverse {
            number.checked_sub(step)
        } else {
            number.checked_add(step)
        }
    }

    pub async fn fetch_headers(&self, storage: &Store) -> Vec<BlockHeader> {
        // According to the spec, we don't need to service non-canonical headers,
        // but geth does, and it helps in reorg scenarios, so we handle that case.
        let start_block = match self.startblock {
            // Only translate a hash to a block number when that hash is the
            // canonical block at its height. Translating a non-canonical (or
            // not-yet-canonical) hash to a number and then reading by number
            // would return a DIFFERENT, canonical block at that height, so the
            // response would not start at the requested hash and the requesting
            // peer would reject the whole batch. For those, keep the hash and
            // serve it directly (walking parents for reverse requests in the
            // loop below), which is exactly what a syncing peer asking for a
            // fork/sync head needs.
            HashOrNumber::Hash(block_hash) => match storage.get_block_number(block_hash).await {
                Ok(Some(block_number))
                    if storage
                        .get_canonical_block_hash(block_number)
                        .await
                        .ok()
                        .flatten()
                        == Some(block_hash) =>
                {
                    HashOrNumber::Number(block_number)
                }
                _ => self.startblock,
            },
            // Don't check if the block number is available
            // because if it it's not, the loop below will
            // break early and return an empty vec.
            HashOrNumber::Number(_) => self.startblock,
        };

        let mut headers = vec![];

        let mut current_block = start_block;

        let limit = if self.limit > BLOCK_HEADER_LIMIT {
            BLOCK_HEADER_LIMIT
        } else {
            self.limit
        };

        for _ in 0..limit {
            let block_header_opt = match get_block_header(storage, current_block) {
                Ok(block_header) => block_header,
                Err(err) => {
                    error!(%err, block_ref=%current_block, "Error accessing DB while building header response for peer");
                    break;
                }
            };
            let Some(block_header) = block_header_opt else {
                trace!(block_ref=%current_block, "Block header not found");
                break;
            };
            // Compute the next block to fetch before moving `block_header`.
            let next_block = match current_block {
                // By hash we only walk descending (reverse) with no skip, by
                // following parent hashes. This serves a non-canonical chain
                // (e.g. a syncing peer's fork/sync head) that cannot be addressed
                // by number. Ascending is not addressable from a hash without
                // knowing the child; skipping (`skip > 0`) reverse-by-hash could
                // be served by walking `skip + 1` parent links per emitted header
                // (as geth's GetAncestor does) but is not implemented here — the
                // syncing peers that use reverse-by-hash all request `skip == 0`.
                // Per spec, serving fewer headers than requested is allowed, so we
                // stop after the single header rather than returning wrong ones.
                HashOrNumber::Hash(_) => (self.reverse && self.skip == 0)
                    .then_some(HashOrNumber::Hash(block_header.parent_hash)),
                HashOrNumber::Number(number) => self.next_number(number).map(HashOrNumber::Number),
            };

            headers.push(block_header);

            match next_block {
                Some(next) => current_block = next,
                None => break,
            }
        }
        headers
    }

    /// Synchronous, cooperatively cancellable counterpart of [`Self::fetch_headers`] intended
    /// to run inside a single bounded `spawn_blocking` job off the Tokio executor.
    ///
    /// Returns `None` if `cancel` fires before completion so the caller can suppress any
    /// partial reply on disconnect/shutdown.
    pub fn fetch_headers_sync(
        &self,
        storage: &Store,
        cancel: &CancellationToken,
    ) -> Option<Vec<BlockHeader>> {
        if cancel.is_cancelled() {
            return None;
        }
        let start_block = match self.startblock {
            HashOrNumber::Hash(block_hash) => match storage.get_block_number_sync(block_hash) {
                Ok(Some(block_number))
                    if storage
                        .get_canonical_block_hash_sync(block_number)
                        .ok()
                        .flatten()
                        == Some(block_hash) =>
                {
                    HashOrNumber::Number(block_number)
                }
                _ => self.startblock,
            },
            HashOrNumber::Number(_) => self.startblock,
        };

        let mut headers = Vec::new();
        let mut current_block = start_block;
        let limit = self.limit.min(BLOCK_HEADER_LIMIT);

        for _ in 0..limit {
            if cancel.is_cancelled() {
                return None;
            }
            let block_header_opt = match get_block_header(storage, current_block) {
                Ok(block_header) => block_header,
                Err(err) => {
                    error!(%err, block_ref=%current_block, "Error accessing DB while building header response for peer");
                    break;
                }
            };
            let Some(block_header) = block_header_opt else {
                trace!(block_ref=%current_block, "Block header not found");
                break;
            };
            let next_block = match current_block {
                HashOrNumber::Hash(_) => (self.reverse && self.skip == 0)
                    .then_some(HashOrNumber::Hash(block_header.parent_hash)),
                HashOrNumber::Number(number) => self.next_number(number).map(HashOrNumber::Number),
            };

            headers.push(block_header);

            match next_block {
                Some(next) => current_block = next,
                None => break,
            }
        }
        Some(headers)
    }
}

fn get_block_header(
    storage: &Store,
    block_ref: HashOrNumber,
) -> Result<Option<BlockHeader>, StoreError> {
    match block_ref {
        HashOrNumber::Hash(block_hash) => storage.get_block_header_by_hash(block_hash),
        HashOrNumber::Number(block_number) => storage.get_block_header(block_number),
    }
}

impl RLPxMessage for GetBlockHeaders {
    const CODE: u8 = 0x03;
    #[allow(clippy::as_conversions)]
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        let limit = self.limit;
        let skip = self.skip;
        let reverse = self.reverse as u8;
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&(self.startblock, limit, skip, reverse))
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let ((start_block, limit, skip, reverse), _): ((HashOrNumber, u64, u64, bool), _) =
            decoder.decode_field("get headers request params")?;
        Ok(Self::new(id, start_block, limit, skip, reverse))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#blockheaders-0x04
#[derive(Debug, Clone)]
pub struct BlockHeaders {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_headers: Vec<BlockHeader>,
}

impl BlockHeaders {
    pub fn new(id: u64, block_headers: Vec<BlockHeader>) -> Self {
        Self { block_headers, id }
    }
}

impl RLPxMessage for BlockHeaders {
    const CODE: u8 = 0x04;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        // Each message is encoded with its own
        // message identifier (code).
        // Go ethereum reference: https://github.com/ethereum/go-ethereum/blob/20bf543a64d7c2a590b18a1e1d907cae65707013/p2p/transport.go#L94
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.block_headers)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (block_headers, _): (Vec<BlockHeader>, _) = decoder.decode_field("headers")?;

        Ok(Self::new(id, block_headers))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getblockbodies-0x05
#[derive(Debug, Clone)]
pub struct GetBlockBodies {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_hashes: Vec<BlockHash>,
}

// Limit taken from here:
// https://github.com/ethereum/go-ethereum/blob/a1093d98eb3260f2abf340903c2d968b2b891c11/eth/protocols/eth/handler.go#L45
pub const BLOCK_BODY_LIMIT: usize = 1024;

/// Target soft response size limit (2 MiB, matching go-ethereum `softResponseLimit`)
/// for `GetBlockBodies` responses served to peers.
pub const BLOCK_BODIES_SOFT_RESPONSE_LIMIT: usize = 2 * 1024 * 1024;

impl GetBlockBodies {
    pub fn new(id: u64, block_hashes: Vec<BlockHash>) -> Self {
        Self { block_hashes, id }
    }
    pub async fn fetch_blocks(&self, storage: &Store) -> Vec<BlockBody> {
        let mut block_bodies = vec![];
        for block_hash in &self.block_hashes {
            match storage.get_block_body_by_hash(*block_hash).await {
                Ok(Some(block)) => {
                    block_bodies.push(block);
                    if block_bodies.len() >= BLOCK_BODY_LIMIT {
                        break;
                    }
                }
                Ok(None) => {
                    continue;
                }
                Err(err) => {
                    error!(
                        "Error accessing DB while building block bodies response for peer: {err}"
                    );
                    return vec![];
                }
            }
        }
        block_bodies
    }

    /// Synchronous, cooperatively cancellable counterpart of [`Self::fetch_blocks`] intended
    /// to run inside a single bounded `spawn_blocking` job.
    ///
    /// Bounds both total hashes visited (including misses, capped at [`BLOCK_BODY_LIMIT`])
    /// and encoded response bytes ([`BLOCK_BODIES_SOFT_RESPONSE_LIMIT`], 2 MiB, always
    /// serving at least one body if present). Returns `None` if `cancel` fires before
    /// completion.
    pub fn fetch_blocks_sync(
        &self,
        storage: &Store,
        cancel: &CancellationToken,
    ) -> Option<Vec<BlockBody>> {
        let id_len = self.id.length();
        let mut block_bodies = Vec::new();
        let mut bodies_payload_bytes = 0usize;
        for block_hash in self.block_hashes.iter().take(BLOCK_BODY_LIMIT) {
            if cancel.is_cancelled() {
                return None;
            }
            match storage.get_block_body_by_hash_sync(*block_hash) {
                Ok(Some(block)) => {
                    let next_payload_bytes = bodies_payload_bytes.saturating_add(block.length());
                    // Charge the complete uncompressed `BlockBodies` RLP response
                    // `RLP([id, RLP([body_0, ...])])` against the soft limit.
                    let candidate_response_len =
                        list_length(id_len.saturating_add(list_length(next_payload_bytes)));
                    if !block_bodies.is_empty()
                        && candidate_response_len > BLOCK_BODIES_SOFT_RESPONSE_LIMIT
                    {
                        break;
                    }
                    bodies_payload_bytes = next_payload_bytes;
                    block_bodies.push(block);
                    if block_bodies.len() >= BLOCK_BODY_LIMIT {
                        break;
                    }
                }
                Ok(None) => {
                    continue;
                }
                Err(err) => {
                    error!(
                        "Error accessing DB while building block bodies response for peer: {err}"
                    );
                    return Some(vec![]);
                }
            }
        }
        Some(block_bodies)
    }
}

impl RLPxMessage for GetBlockBodies {
    const CODE: u8 = 0x05;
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

/// The most transactions a beacon block's execution payload can hold
/// (`MAX_TRANSACTIONS_PER_PAYLOAD`), so no block after the merge commits to more. Bounds the
/// work of a transactions root over raw items, which can be a byte each.
const MAX_TRANSACTIONS_PER_PAYLOAD: usize = 1 << 20;

/// One body of a [`BlockBodies`] message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedBlockBody {
    /// Every transaction decodes. Whether a header commits to the body is not checked yet.
    Valid(BlockBody),
    /// The body is well formed, but holds a transaction that does not decode.
    UndecodableTransactions(UndecodableBlockBody),
}

impl RLPDecode for DecodedBlockBody {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        match BlockBody::decode_unfinished(rlp) {
            Ok((body, rest)) => Ok((Self::Valid(body), rest)),
            Err(error) => UndecodableBlockBody::decode_unfinished(rlp)
                .map(|(body, rest)| (Self::UndecodableTransactions(body), rest))
                .map_err(|_| error),
        }
    }
}

/// A well-formed block body holding a transaction that does not decode.
///
/// A block whose header commits to it is invalid, whoever served it: the header binds what the
/// trie holds of the transactions, and no list of ones that decode has it. Without such a
/// header it proves nothing, and its sender made it up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndecodableBlockBody {
    /// The payload of the RLP list of transactions, as received. Kept whole rather than as
    /// one buffer per item, which would multiply the size of a message of tiny items.
    transactions: Vec<u8>,
    ommers: Vec<BlockHeader>,
    withdrawals: Option<Vec<Withdrawal>>,
    /// Why the first transaction that does not decode fails to.
    error: RLPDecodeError,
}

impl UndecodableBlockBody {
    /// Why the body's first undecodable transaction fails to decode.
    pub fn error(&self) -> &RLPDecodeError {
        &self.error
    }

    /// The first of `headers` that commits to this body, which proves its block invalid. None
    /// does when the body has the transactions root of one whose transactions decode: a peer
    /// can put the trie value of a frame transaction, which does not decode, in its place.
    pub fn committing_header<'a>(&self, headers: &'a [BlockHeader]) -> Option<&'a BlockHeader> {
        let transactions = encoded_transactions(&self.transactions).ok()?;
        let transactions_root = compute_encoded_transactions_root(&transactions, &NativeCrypto)?;
        let ommers_hash = H256(NativeCrypto.keccak256(&self.ommers.encode_to_vec()));
        // Present exactly when the header has a withdrawals root, as `validate_block_body` asks.
        let withdrawals_root = self
            .withdrawals
            .as_ref()
            .map(|withdrawals| compute_withdrawals_root(withdrawals, &NativeCrypto));
        headers.iter().find(|header| {
            header.transactions_root == transactions_root
                && header.ommers_hash == ommers_hash
                && header.withdrawals_root == withdrawals_root
        })
    }
}

impl RLPDecode for UndecodableBlockBody {
    /// Fails unless the body is well formed and one of its transactions does not decode.
    ///
    /// The transactions are decoded from their EIP-2718 encoding, not from the items of the
    /// message. The two can disagree: a legacy transaction wrapped in a byte string is not
    /// a valid item, but it has the same trie value as the unwrapped one. Judging the item
    /// would let a peer pass off a valid block as invalid by re-wrapping its transactions.
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (transactions, decoder) = decoder.get_encoded_item_ref()?;
        let (true, transactions, _) = decode_rlp_item(transactions)? else {
            return Err(RLPDecodeError::UnexpectedString);
        };
        let Some(error) = encoded_transactions(transactions)?
            .into_iter()
            .find_map(|value| Transaction::decode_canonical(value).err())
        else {
            return Err(RLPDecodeError::MalformedData);
        };
        let (ommers, decoder) = decoder.decode_field("ommers")?;
        let (withdrawals, decoder) = decoder.decode_optional_field();
        let rest = decoder.finish()?;
        let body = Self {
            transactions: transactions.to_vec(),
            ommers,
            withdrawals,
            error,
        };
        Ok((body, rest))
    }
}

/// The items of `transactions`, the payload of a body's list of transactions, in their EIP-2718
/// encoding: a legacy transaction is an RLP list and stays whole, a typed one is a byte string
/// and loses its prefix.
fn encoded_transactions(mut transactions: &[u8]) -> Result<Vec<&[u8]>, RLPDecodeError> {
    let mut values = Vec::new();
    while !transactions.is_empty() {
        if values.len() == MAX_TRANSACTIONS_PER_PAYLOAD {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (item, rest) = get_item_with_prefix(transactions)?;
        let (is_list, payload, _) = decode_rlp_item(item)?;
        values.push(if is_list { item } else { payload });
        transactions = rest;
    }
    Ok(values)
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#blockbodies-0x06
#[derive(Debug, Clone)]
pub struct BlockBodies {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_bodies: Vec<DecodedBlockBody>,
}

impl BlockBodies {
    pub fn new(id: u64, block_bodies: Vec<BlockBody>) -> Self {
        Self {
            block_bodies: block_bodies
                .into_iter()
                .map(DecodedBlockBody::Valid)
                .collect(),
            id,
        }
    }
}

impl RLPxMessage for BlockBodies {
    const CODE: u8 = 0x06;
    /// Fails if a body holds an undecodable transaction: this node has no such block to serve.
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut block_bodies = vec![];
        let mut encoder = Encoder::new(&mut block_bodies);
        for body in &self.block_bodies {
            let DecodedBlockBody::Valid(body) = body else {
                return Err(RLPEncodeError::Custom(
                    "a block body with an undecodable transaction is never served".to_string(),
                ));
            };
            encoder = encoder.encode_field(body);
        }
        encoder.finish();

        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_raw(&block_bodies)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (block_bodies, decoder) = decoder.get_encoded_item_ref()?;
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }
        let block_bodies = decode_bodies(block_bodies)?;

        Ok(Self { id, block_bodies })
    }
}

/// Decodes the RLP list of bodies of a [`BlockBodies`] message.
///
/// Fails at the first body past [`MAX_BLOCK_BODIES_TO_REQUEST`], the most this node asks for at
/// once, before decoding it. An empty body takes 3 bytes, so a message can hold millions, each
/// many times larger once decoded.
fn decode_bodies(encoded: &[u8]) -> Result<Vec<DecodedBlockBody>, RLPDecodeError> {
    let (true, mut remaining, _) = decode_rlp_item(encoded)? else {
        return Err(RLPDecodeError::UnexpectedString);
    };
    let mut bodies = Vec::new();
    while !remaining.is_empty() {
        if bodies.len() == MAX_BLOCK_BODIES_TO_REQUEST {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (body, rest) = DecodedBlockBody::decode_unfinished(remaining)?;
        bodies.push(body);
        remaining = rest;
    }
    Ok(bodies)
}

/// An in-memory store holding a canonical chain of `len` headers (`len > 0`), numbered
/// from 0 and each linked to its parent. For the header-serving tests and the
/// `block_headers` fuzz target.
#[cfg(any(test, feature = "fuzzing"))]
#[allow(clippy::expect_used)]
pub async fn store_with_header_chain(len: u64) -> Store {
    let store =
        Store::new("", ethrex_storage::EngineType::InMemory).expect("in-memory store opens");
    let mut headers: Vec<BlockHeader> = Vec::new();
    for number in 0..len {
        let parent_hash = headers.last().map(BlockHeader::hash).unwrap_or_default();
        headers.push(BlockHeader {
            number,
            parent_hash,
            ..Default::default()
        });
    }
    store
        .add_block_headers(headers.clone())
        .await
        .expect("headers are stored");
    let canonical = headers.iter().map(|h| (h.number, h.hash())).collect();
    let head = headers.last().expect("a chain of at least one header");
    store
        .forkchoice_update(canonical, head.number, head.hash(), None, None)
        .await
        .expect("the chain becomes canonical");
    store
}

#[cfg(test)]
mod fetch_headers_tests {
    use super::*;

    async fn served(start: u64, limit: u64, skip: u64, reverse: bool) -> Vec<u64> {
        let store = store_with_header_chain(8).await;
        GetBlockHeaders::new(1, HashOrNumber::Number(start), limit, skip, reverse)
            .fetch_headers(&store)
            .await
            .iter()
            .map(|header| header.number)
            .collect()
    }

    /// Found by the `block_headers` fuzz target. The peer's `skip` and start number fed
    /// `skip + 1`, its negation as `i64` and `number + step` unchecked: a skip near
    /// `u64::MAX` or `2^63` panicked the connection task wherever overflow checks are on,
    /// and in release wrapped to a step of 0 that served one header `limit` times.
    #[tokio::test]
    async fn get_block_headers_with_a_huge_skip_stops_instead_of_overflowing() {
        for reverse in [false, true] {
            for skip in [u64::MAX, u64::MAX - 1, i64::MAX as u64, 1 << 63] {
                assert_eq!(served(3, 5, skip, reverse).await, [3], "skip {skip}");
            }
        }
        // Ordinary requests are served as before.
        assert_eq!(served(0, 3, 1, false).await, [0, 2, 4]);
        assert_eq!(served(5, 3, 0, true).await, [5, 4, 3]);
        assert_eq!(served(1, 5, 0, true).await, [1, 0]);
        assert_eq!(served(6, 5, 0, false).await, [6, 7]);
        assert!(served(u64::MAX, 5, 0, false).await.is_empty());
    }
}

#[cfg(test)]
mod block_bodies_tests {
    use super::*;
    use crate::scripted_peer::{
        block_bodies_payload, decodable, encoded_body, list, transaction_item, transactions_root,
        undecodable,
    };
    use ethrex_common::types::{
        EIP1559Transaction, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction,
        FeeTokenTransaction, FrameTransaction, LegacyTransaction, PrivilegedL2Transaction,
        compute_transactions_root,
    };

    /// A header after Shanghai that commits to the given transactions, each in its EIP-2718
    /// encoding, with no ommers and no withdrawals.
    fn header(transactions: &[Vec<u8>]) -> BlockHeader {
        let body = BlockBody::empty();
        BlockHeader {
            transactions_root: transactions_root(transactions),
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            withdrawals_root: body
                .withdrawals
                .map(|withdrawals| compute_withdrawals_root(&withdrawals, &NativeCrypto)),
            ..Default::default()
        }
    }

    fn decode(body: Vec<u8>) -> Result<DecodedBlockBody, RLPDecodeError> {
        let mut message = BlockBodies::decode(&block_bodies_payload(7, &[body]))?;
        assert_eq!(message.id, 7);
        assert_eq!(message.block_bodies.len(), 1);
        Ok(message.block_bodies.remove(0))
    }

    /// The items of a body's list of transactions SHALL give the encodings the header's
    /// transactions root is computed from, for every transaction type and past the trie's
    /// one-byte keys.
    #[test]
    fn raw_transactions_have_the_root_of_the_decoded_ones() {
        let types = [
            Transaction::LegacyTransaction(LegacyTransaction::default()),
            Transaction::EIP2930Transaction(EIP2930Transaction::default()),
            Transaction::EIP1559Transaction(EIP1559Transaction::default()),
            Transaction::EIP4844Transaction(EIP4844Transaction::default()),
            Transaction::EIP7702Transaction(EIP7702Transaction::default()),
            Transaction::FrameTransaction(FrameTransaction::default()),
            Transaction::PrivilegedL2Transaction(PrivilegedL2Transaction::default()),
            Transaction::FeeTokenTransaction(FeeTokenTransaction::default()),
        ];
        let blocks = types.iter().map(|tx| vec![tx.clone()]).chain(
            [0, 6, 15, 16, 17, 130].map(|len| types.iter().cycle().take(len).cloned().collect()),
        );
        for transactions in blocks {
            let encoded = transactions.encode_to_vec();
            let (_, items, _) = decode_rlp_item(&encoded).unwrap();
            let encoded = encoded_transactions(items).unwrap();
            for (encoded, tx) in encoded.iter().zip(&transactions) {
                assert_eq!(*encoded, tx.encode_canonical_to_vec(), "{:?}", tx.tx_type());
            }
            assert_eq!(
                compute_encoded_transactions_root(&encoded, &NativeCrypto),
                compute_transactions_root(&transactions, &NativeCrypto).ok(),
                "{} transactions",
                transactions.len()
            );
        }
    }

    #[test]
    fn a_body_whose_transactions_decode_is_valid() {
        let transactions = [decodable(), decodable()];
        let DecodedBlockBody::Valid(body) = decode(encoded_body(&transactions)).unwrap() else {
            panic!("the transactions decode");
        };
        assert_eq!(body.transactions.len(), 2);
        assert_eq!(body.withdrawals, Some(vec![]));
    }

    /// A body with a transaction that does not decode SHALL be kept, whatever is wrong with
    /// the transaction and wherever it is, and match the header committing to it alone.
    #[test]
    fn an_undecodable_transaction_keeps_its_body() {
        for (what, tx) in undecodable() {
            for transactions in [
                vec![tx.clone()],
                vec![decodable(), tx.clone()],
                vec![tx.clone(), decodable()],
            ] {
                let DecodedBlockBody::UndecodableTransactions(body) =
                    decode(encoded_body(&transactions)).expect(what)
                else {
                    panic!("{what}: the body decoded");
                };
                assert_eq!(
                    Some(body.error()),
                    Transaction::decode_canonical(&tx).err().as_ref(),
                    "{what}"
                );
                let committing = header(&transactions);
                let other = header(&[decodable()]);
                assert_eq!(
                    body.committing_header(&[other.clone(), committing.clone()]),
                    Some(&committing),
                    "{what}"
                );
                assert_eq!(body.committing_header(&[other]), None, "{what}");
            }
        }
    }

    /// Every part of the body SHALL match the header, withdrawals present exactly when the
    /// header has their root.
    #[test]
    fn an_undecodable_body_matches_a_header_only_as_a_whole() {
        let transactions = [vec![0x05, 0xc0]];
        let committing = header(&transactions);
        let decode_undecodable = |body| match decode(body) {
            Ok(DecodedBlockBody::UndecodableTransactions(body)) => body,
            other => panic!("not an undecodable body: {other:?}"),
        };

        let body = decode_undecodable(encoded_body(&transactions));
        let ommer = BlockHeader::default();
        for header in [
            BlockHeader {
                withdrawals_root: None,
                ..committing.clone()
            },
            BlockHeader {
                withdrawals_root: Some(H256::repeat_byte(1)),
                ..committing.clone()
            },
            BlockHeader {
                ommers_hash: H256(NativeCrypto.keccak256(&vec![ommer.clone()].encode_to_vec())),
                ..committing.clone()
            },
            BlockHeader {
                transactions_root: H256::repeat_byte(1),
                ..committing.clone()
            },
        ] {
            assert_eq!(body.committing_header(&[header]), None);
        }

        let items = list(&[transaction_item(&transactions[0])]);
        let no_ommers = Vec::<BlockHeader>::new().encode_to_vec();
        let without_withdrawals = decode_undecodable(list(&[items.clone(), no_ommers]));
        assert_eq!(
            without_withdrawals.committing_header(std::slice::from_ref(&committing)),
            None
        );
        let with_ommer = decode_undecodable(list(&[
            items,
            vec![ommer].encode_to_vec(),
            Vec::<Withdrawal>::new().encode_to_vec(),
        ]));
        assert_eq!(with_ommer.committing_header(&[committing]), None);
    }

    /// A legacy transaction wrapped in a byte string does not decode as an item, yet has the
    /// trie value of the unwrapped one. A peer SHALL NOT be able to use that to turn a valid
    /// block's body into one that proves the block invalid.
    #[test]
    fn a_rewrapped_legacy_transaction_proves_nothing() {
        let legacy = Transaction::LegacyTransaction(LegacyTransaction::default());
        let wrapped = <[u8] as RLPEncode>::encode_to_vec(&legacy.encode_canonical_to_vec());
        assert!(Transaction::decode(&wrapped).is_err());
        let body = |items: &[Vec<u8>]| {
            list(&[
                list(items),
                Vec::<BlockHeader>::new().encode_to_vec(),
                Vec::<Withdrawal>::new().encode_to_vec(),
            ])
        };
        assert!(decode(body(&[legacy.encode_to_vec()])).is_ok());
        assert!(decode(body(std::slice::from_ref(&wrapped))).is_err());
        assert!(decode(body(&[transaction_item(&decodable()), wrapped])).is_err());
    }

    /// The trie value of a frame transaction does not decode, yet gives a body the transactions
    /// root of the one with the transaction. A peer SHALL NOT be able to use that to turn a
    /// valid block's body into one that proves the block invalid.
    #[test]
    fn a_frame_transaction_served_as_its_trie_value_proves_nothing() {
        let frame = FrameTransaction::default();
        let trie_value = frame.trie_value().unwrap().to_vec();
        let encoded = Transaction::FrameTransaction(frame).encode_canonical_to_vec();
        for (valid, forged) in [
            (vec![encoded.clone()], vec![trie_value.clone()]),
            (vec![decodable(), encoded], vec![decodable(), trie_value]),
        ] {
            let header = header(&valid);
            let Ok(DecodedBlockBody::Valid(body)) = decode(encoded_body(&valid)) else {
                panic!("the transactions decode");
            };
            assert_eq!(
                compute_transactions_root(&body.transactions, &NativeCrypto),
                Ok(header.transactions_root)
            );
            let Ok(DecodedBlockBody::UndecodableTransactions(body)) = decode(encoded_body(&forged))
            else {
                panic!("a trie value decoded");
            };
            assert_eq!(body.committing_header(&[header]), None);
        }
    }

    /// Only the transactions may fail to decode: anything else wrong with the message SHALL
    /// make it undecodable, whether or not a transaction is too.
    #[test]
    fn a_malformed_message_does_not_decode() {
        let no_ommers = || Vec::<BlockHeader>::new().encode_to_vec();
        let no_withdrawals = || Vec::<Withdrawal>::new().encode_to_vec();
        let string = || <[u8] as RLPEncode>::encode_to_vec(b"not a list");
        for tx in [decodable(), vec![0x05, 0xc0]] {
            let item = transaction_item(&tx);
            let items = || list(std::slice::from_ref(&item));
            for (what, body) in [
                ("no ommers", list(&[items()])),
                (
                    "ommers that are no list",
                    list(&[items(), string(), no_withdrawals()]),
                ),
                (
                    "a malformed ommer",
                    list(&[items(), list(&[string()]), no_withdrawals()]),
                ),
                (
                    "withdrawals that are no list",
                    list(&[items(), no_ommers(), string()]),
                ),
                (
                    "a malformed withdrawal",
                    list(&[items(), no_ommers(), list(&[string()])]),
                ),
                (
                    "a fourth field",
                    list(&[items(), no_ommers(), no_withdrawals(), no_withdrawals()]),
                ),
                (
                    "transactions that are no list",
                    list(&[string(), no_ommers(), no_withdrawals()]),
                ),
                (
                    // A string of 10 bytes that holds one.
                    "a truncated item",
                    list(&[
                        list(&[item.clone(), vec![0x8a, 1]]),
                        no_ommers(),
                        no_withdrawals(),
                    ]),
                ),
                (
                    // The one-byte string 0x01, which is its own encoding.
                    "an item that is not canonical RLP",
                    list(&[
                        list(&[item.clone(), vec![0x81, 1]]),
                        no_ommers(),
                        no_withdrawals(),
                    ]),
                ),
                ("a body that is no list", string()),
            ] {
                assert!(decode(body).is_err(), "{what}");
            }

            let body = encoded_body(std::slice::from_ref(&tx));
            let bodies = list(std::slice::from_ref(&body));
            let id = 7u64.encode_to_vec();
            let decode = |message: Vec<u8>| {
                BlockBodies::decode(&snappy_compress(message).expect("compresses"))
            };
            assert!(decode(list(&[id.clone(), bodies.clone()])).is_ok());
            assert!(decode(list(&[id.clone(), bodies.clone(), vec![0x01]])).is_err());
            assert!(decode([list(&[id.clone(), bodies]), vec![0x01]].concat()).is_err());
            assert!(decode(list(std::slice::from_ref(&id))).is_err());
        }
    }

    /// No block holds more transactions than a beacon block's payload can, so a body that
    /// does SHALL be refused before any work on its transactions root.
    #[test]
    fn a_body_with_too_many_transactions_does_not_decode() {
        let at_the_limit = vec![0x05; MAX_TRANSACTIONS_PER_PAYLOAD];
        assert_eq!(
            encoded_transactions(&at_the_limit).map(|encoded| encoded.len()),
            Ok(MAX_TRANSACTIONS_PER_PAYLOAD)
        );
        let over_the_limit = [at_the_limit, vec![0x05]].concat();
        assert_eq!(
            encoded_transactions(&over_the_limit),
            Err(RLPDecodeError::InvalidLength)
        );
    }

    /// A message SHALL be refused at the first body past what a request can ask for, whatever
    /// follows it: here bytes that do not decode as a body, which SHALL go unread.
    #[test]
    fn a_message_with_more_bodies_than_a_request_asks_for_does_not_decode() {
        for body in [
            list(&[list(&[]), list(&[])]),
            encoded_body(&[]),
            encoded_body(&[vec![0x05, 0xc0]]),
        ] {
            let mut bodies = vec![body; MAX_BLOCK_BODIES_TO_REQUEST];
            let message = BlockBodies::decode(&block_bodies_payload(7, &bodies)).unwrap();
            assert_eq!(message.id, 7);
            assert_eq!(message.block_bodies.len(), MAX_BLOCK_BODIES_TO_REQUEST);

            for excess in [bodies[0].clone(), vec![0x01]] {
                bodies.push(excess);
                let refused = BlockBodies::decode(&block_bodies_payload(7, &bodies));
                assert_eq!(
                    refused.map(|message| message.block_bodies.len()),
                    Err(RLPDecodeError::InvalidLength)
                );
                bodies.pop();
            }
        }
        let empty = BlockBodies::decode(&block_bodies_payload(7, &[])).unwrap();
        assert!(empty.block_bodies.is_empty());
    }

    /// The node SHALL serve its blocks as before, and fail rather than serve an undecodable
    /// body.
    #[test]
    fn only_valid_bodies_are_encoded() {
        let body = BlockBody {
            transactions: vec![
                Transaction::LegacyTransaction(LegacyTransaction::default()),
                Transaction::decode_canonical(&decodable()).unwrap(),
            ],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let bodies = vec![body.clone(), BlockBody::empty()];
        let mut encoded = Vec::new();
        BlockBodies::new(7, bodies.clone())
            .encode(&mut encoded)
            .unwrap();
        assert_eq!(
            encoded,
            block_bodies_payload(
                7,
                &[body.encode_to_vec(), BlockBody::empty().encode_to_vec()]
            )
        );
        assert_eq!(
            BlockBodies::decode(&encoded).unwrap().block_bodies,
            bodies
                .into_iter()
                .map(DecodedBlockBody::Valid)
                .collect::<Vec<_>>()
        );

        let undecodable = decode(encoded_body(&[vec![0x05, 0xc0]])).unwrap();
        let message = BlockBodies {
            id: 7,
            block_bodies: vec![DecodedBlockBody::Valid(body), undecodable],
        };
        let mut encoded = Vec::new();
        assert!(message.encode(&mut encoded).is_err());
        assert!(encoded.is_empty());
    }
}
