use crate::rlpx::{
    message::RLPxMessage,
    utils::{finish_exact, snappy_compress, snappy_decompress},
};
use bytes::BufMut;
use ethrex_common::types::{BlockBody, BlockHash, BlockHeader, BlockNumber};
use ethrex_rlp::{
    decode::RLPDecode,
    encode::{RLPEncode, list_length},
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::{Store, error::StoreError, history_file::HistoryDecodeLimit};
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
        let ((start_block, limit, skip, reverse), decoder): ((HashOrNumber, u64, u64, bool), _) =
            decoder.decode_field("get headers request params")?;
        finish_exact(decoder)?;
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
        let (block_headers, decoder): (Vec<BlockHeader>, _) = decoder.decode_field("headers")?;
        finish_exact(decoder)?;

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

/// The bodies of a response to a [`GetBlockBodies`], whose message stays within
/// [`BLOCK_BODIES_SOFT_RESPONSE_LIMIT`].
struct BodiesResponse {
    id_len: usize,
    payload_len: usize,
    bodies: Vec<BlockBody>,
}

impl BodiesResponse {
    fn new(id: u64) -> Self {
        Self {
            id_len: id.length(),
            payload_len: 0,
            bodies: Vec::new(),
        }
    }

    /// Adds `body` unless it takes the uncompressed message `[id, [body, ...]]` past the
    /// limit, and returns whether it was added. The first body always is.
    fn push(&mut self, body: BlockBody) -> bool {
        let payload_len = self.payload_len.saturating_add(body.length());
        let message_len = list_length(self.id_len.saturating_add(list_length(payload_len)));
        if !self.bodies.is_empty() && message_len > BLOCK_BODIES_SOFT_RESPONSE_LIMIT {
            return false;
        }
        self.payload_len = payload_len;
        self.bodies.push(body);
        true
    }
}

/// Whether this node no longer keeps the body and receipts of block `hash`: a block it knows,
/// other than genesis, below the earliest one whose payload it keeps. Its receipts read as
/// none, which a peer would take for a block without transactions.
///
/// Asked once a read of the payload found nothing: payloads are deleted in the write that
/// raises the earliest block, so reading that block first could miss a deletion in between.
pub(crate) async fn payload_pruned(storage: &Store, hash: BlockHash) -> Result<bool, StoreError> {
    let Some(number) = storage.get_block_number(hash).await? else {
        return Ok(false);
    };
    Ok(number > 0 && number < storage.get_earliest_block_number().await?)
}

/// Synchronous counterpart of [`payload_pruned`] for bounded `spawn_blocking` RLPx handlers.
pub(crate) fn payload_pruned_sync(storage: &Store, hash: BlockHash) -> Result<bool, StoreError> {
    let Some(number) = storage.get_block_number_sync(hash)? else {
        return Ok(false);
    };
    Ok(number > 0 && number < storage.get_earliest_block_number_sync()?)
}

impl GetBlockBodies {
    pub fn new(id: u64, block_hashes: Vec<BlockHash>) -> Self {
        Self { block_hashes, id }
    }

    /// The bodies of the requested blocks that the node has, in order: of the first
    /// [`BLOCK_BODY_LIMIT`] hashes, up to [`BLOCK_BODIES_SOFT_RESPONSE_LIMIT`] of response. The
    /// answer stops at the first block whose payload it no longer keeps, so a peer matching
    /// bodies to the blocks it asked for in order never takes one for an earlier block's.
    pub async fn fetch_blocks(&self, storage: &Store) -> Vec<BlockBody> {
        let mut response = BodiesResponse::new(self.id);
        for block_hash in self.block_hashes.iter().take(BLOCK_BODY_LIMIT) {
            match storage.get_block_body_by_hash(*block_hash).await {
                Ok(Some(block)) => {
                    if !response.push(block) {
                        break;
                    }
                }
                Ok(None) => match payload_pruned(storage, *block_hash).await {
                    Ok(true) => break,
                    Ok(false) => continue,
                    Err(err) => {
                        error!(
                            "Error accessing DB while building block bodies response for peer: {err}"
                        );
                        return vec![];
                    }
                },
                Err(err) => {
                    error!(
                        "Error accessing DB while building block bodies response for peer: {err}"
                    );
                    return vec![];
                }
            }
        }
        response.bodies
    }

    /// Synchronous, cooperatively cancellable counterpart of [`Self::fetch_blocks`] intended
    /// to run inside a single bounded `spawn_blocking` job.
    ///
    /// Bounds both total hashes visited (including misses, capped at [`BLOCK_BODY_LIMIT`])
    /// and encoded response bytes ([`BLOCK_BODIES_SOFT_RESPONSE_LIMIT`], 2 MiB, always
    /// serving at least one body if present), and how much mounted history is decompressed for
    /// them ([`HistoryDecodeLimit::for_peer_request`]). Stops at the first pruned block. Returns
    /// `None` if `cancel` fires before completion.
    pub fn fetch_blocks_sync(
        &self,
        storage: &Store,
        cancel: &CancellationToken,
    ) -> Option<Vec<BlockBody>> {
        let _decode_limit = HistoryDecodeLimit::for_peer_request();
        let mut response = BodiesResponse::new(self.id);
        for block_hash in self.block_hashes.iter().take(BLOCK_BODY_LIMIT) {
            if cancel.is_cancelled() {
                return None;
            }
            match storage.get_block_body_by_hash_sync(*block_hash) {
                Ok(Some(block)) => {
                    if !response.push(block) {
                        break;
                    }
                }
                Ok(None) => match payload_pruned_sync(storage, *block_hash) {
                    Ok(true) => break,
                    Ok(false) => continue,
                    Err(err) => {
                        error!(
                            "Error accessing DB while building block bodies response for peer: {err}"
                        );
                        return Some(vec![]);
                    }
                },
                Err(StoreError::HistoryDecodeLimitReached) => break,
                Err(err) => {
                    error!(
                        "Error accessing DB while building block bodies response for peer: {err}"
                    );
                    return Some(vec![]);
                }
            }
        }
        Some(response.bodies)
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
        let (block_hashes, decoder): (Vec<BlockHash>, _) = decoder.decode_field("blockHashes")?;
        finish_exact(decoder)?;

        Ok(Self::new(id, block_hashes))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#blockbodies-0x06
#[derive(Debug, Clone)]
pub struct BlockBodies {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub block_bodies: Vec<BlockBody>,
}

impl BlockBodies {
    pub fn new(id: u64, block_bodies: Vec<BlockBody>) -> Self {
        Self { block_bodies, id }
    }
}

impl RLPxMessage for BlockBodies {
    const CODE: u8 = 0x06;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.block_bodies)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (block_bodies, decoder): (Vec<BlockBody>, _) = decoder.decode_field("blockBodies")?;
        finish_exact(decoder)?;

        Ok(Self::new(id, block_bodies))
    }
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
mod fetch_bodies_tests {
    use super::*;
    use ethrex_common::types::{Block, EIP1559Transaction, Transaction};
    use ethrex_storage::EngineType;

    /// A block whose body holds one transaction with `data_len` bytes of calldata.
    fn block(number: u64, data_len: usize) -> Block {
        let transaction = EIP1559Transaction {
            data: vec![0xab; data_len].into(),
            ..Default::default()
        };
        Block {
            header: BlockHeader {
                number,
                ..Default::default()
            },
            body: BlockBody {
                transactions: vec![Transaction::EIP1559Transaction(transaction)],
                ..Default::default()
            },
        }
    }

    /// The bodies served for `hashes`, which both ways of fetching them agree on.
    async fn served(store: &Store, hashes: Vec<BlockHash>) -> Vec<BlockBody> {
        let request = GetBlockBodies::new(1, hashes);
        let bodies = request.fetch_blocks(store).await;
        let bodies_sync = request
            .fetch_blocks_sync(store, &CancellationToken::new())
            .expect("not cancelled");
        assert_eq!(bodies, bodies_sync);
        bodies
    }

    #[tokio::test]
    async fn bodies_are_served_within_the_count_and_size_limits() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let small = block(1, 10);
        let medium: Vec<_> = (2..6).map(|number| block(number, 600 * 1024)).collect();
        let large = block(7, BLOCK_BODIES_SOFT_RESPONSE_LIMIT + 1);
        for block in medium.iter().chain([&small, &large]) {
            store.add_block(block.clone()).await.expect("stored");
        }
        let medium_hashes: Vec<_> = medium.iter().map(Block::hash).collect();

        // Unknown hashes count too, so a known block after the limit is not reached.
        let mut hashes = vec![BlockHash::repeat_byte(0xff); BLOCK_BODY_LIMIT];
        hashes.push(small.hash());
        assert!(served(&store, hashes).await.is_empty());
        let hashes = vec![small.hash(); BLOCK_BODY_LIMIT + 1];
        assert_eq!(served(&store, hashes).await.len(), BLOCK_BODY_LIMIT);

        // Three bodies of 600 KiB fit in 2 MiB, and a fourth does not.
        let bodies = served(&store, medium_hashes.clone()).await;
        assert_eq!(bodies.len(), 3);
        let mut message = vec![];
        BlockBodies::new(1, bodies)
            .encode(&mut message)
            .expect("encode");
        let message_len = snappy_decompress(&message).expect("decompress").len();
        assert!(message_len <= BLOCK_BODIES_SOFT_RESPONSE_LIMIT);

        // The first body is served whatever its size, and nothing after it.
        let hashes = vec![large.hash(), small.hash()];
        assert_eq!(
            served(&store, hashes).await,
            std::slice::from_ref(&large.body)
        );
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;
    use crate::rlpx::eth::receipts::{
        GetReceipts, GetReceipts70, Receipts68, Receipts69, Receipts70,
    };
    use ethrex_common::types::{Receipt, TxType};
    use ethrex_rlp::decode::decode_rlp_item;

    /// Checks that `message` decodes, and that it does not with an item after its last one,
    /// or with a byte after its list.
    fn rejects_an_extra_item_and_trailing_bytes<M: RLPxMessage>(message: M) {
        let name = core::any::type_name::<M>();
        let mut encoded = vec![];
        message.encode(&mut encoded).expect("encode");
        assert!(M::decode(&encoded).is_ok(), "{name}");

        let list = snappy_decompress(&encoded).expect("decompress");
        let (_, payload, _) = decode_rlp_item(&list).expect("list");
        let mut extended = vec![];
        Encoder::new(&mut extended)
            .encode_raw(payload)
            .encode_field(&0u64)
            .finish();
        let extended = snappy_compress(extended).expect("compress");
        assert!(M::decode(&extended).is_err(), "{name} with an extra item");

        let mut trailing = list;
        trailing.push(0x80);
        let trailing = snappy_compress(trailing).expect("compress");
        assert!(M::decode(&trailing).is_err(), "{name} with a trailing byte");
    }

    #[test]
    fn messages_with_an_extra_item_or_trailing_bytes_are_rejected() {
        let receipts = || {
            vec![vec![
                Receipt::new(TxType::Legacy, true, 21_000, vec![]),
                Receipt::new(TxType::EIP1559, false, 42_000, vec![]),
            ]]
        };
        rejects_an_extra_item_and_trailing_bytes(GetBlockHeaders::new(
            1,
            HashOrNumber::Number(2),
            3,
            0,
            false,
        ));
        rejects_an_extra_item_and_trailing_bytes(BlockHeaders::new(
            1,
            vec![BlockHeader::default()],
        ));
        rejects_an_extra_item_and_trailing_bytes(GetBlockBodies::new(1, vec![BlockHash::zero()]));
        rejects_an_extra_item_and_trailing_bytes(BlockBodies::new(1, vec![BlockBody::default()]));
        rejects_an_extra_item_and_trailing_bytes(GetReceipts::new(1, vec![BlockHash::zero()]));
        rejects_an_extra_item_and_trailing_bytes(GetReceipts70::new(1, 2, vec![BlockHash::zero()]));
        rejects_an_extra_item_and_trailing_bytes(Receipts68::new(1, receipts()));
        rejects_an_extra_item_and_trailing_bytes(Receipts69::new(1, receipts()));
        rejects_an_extra_item_and_trailing_bytes(Receipts70::new(1, true, receipts()));
    }
}
