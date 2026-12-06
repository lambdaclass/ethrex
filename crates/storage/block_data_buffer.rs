use std::collections::VecDeque;
use std::sync::Arc;

use ethrex_common::H256;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::types::{
    Block, BlockBody, BlockHash, BlockHeader, BlockNumber, Code, Receipt, Transaction,
};
use ethrex_crypto::NativeCrypto;
use rustc_hash::{FxHashMap, FxHashSet};

/// Block data held in memory after `newPayload` returns, before the background
/// flusher writes it to RocksDB. One per block hash (holds reorg siblings).
#[derive(Debug, Clone)]
pub struct BufferedBlock {
    pub header: BlockHeader,
    pub body: ethrex_common::types::VerifiedBlockBody,
    pub number: BlockNumber,
    pub receipts: Vec<Receipt>,
}

/// Crate-sealed pairing of a block's header, immutable [`ethrex_common::types::VerifiedBlockBody`],
/// and exact verified canonical transaction hashes, constructible only from a sealed
/// [`ethrex_common::types::DecodedBlock`] / [`ethrex_common::types::SealedBlock`] or by sealing
/// a raw block with [`NativeCrypto`].
#[derive(Debug, Clone)]
pub(crate) struct VerifiedBlockWithTxHashes {
    header: BlockHeader,
    body: ethrex_common::types::VerifiedBlockBody,
}

impl VerifiedBlockWithTxHashes {
    pub(crate) fn from_decoded(decoded: ethrex_common::types::DecodedBlock) -> Self {
        let header_hash = decoded.block().hash();
        let (header, body) = decoded.into_storage_parts(&NativeCrypto);
        let _ = header.hash.set(header_hash);
        Self { header, body }
    }

    pub(crate) fn from_sealed(sealed: ethrex_common::types::SealedBlock) -> Self {
        let header_hash = sealed.block().hash();
        let (header, body) = sealed.into_storage_parts(&NativeCrypto);
        let _ = header.hash.set(header_hash);
        Self { header, body }
    }

    pub(crate) fn from_block(block: Block) -> Self {
        Self::from_sealed(ethrex_common::types::SealedBlock::new(block))
    }

    pub(crate) fn header(&self) -> &BlockHeader {
        &self.header
    }

    pub(crate) fn hash(&self) -> BlockHash {
        self.header.hash()
    }
}

#[derive(Debug, Clone)]
struct BufferedEntry {
    block: Arc<BufferedBlock>,
}

/// Compact storage for transaction locations in [`BlockDataBuffer`].
///
/// The overwhelming majority of transactions appear in only one buffered block; storing a
/// single location inline avoids allocating a heap `Vec` per transaction on every block.
#[derive(Debug, Clone)]
enum TxLocations {
    One((BlockNumber, BlockHash, u64)),
    Many(Vec<(BlockNumber, BlockHash, u64)>),
}

impl TxLocations {
    fn push(&mut self, loc: (BlockNumber, BlockHash, u64)) {
        match self {
            Self::One(first) => {
                let first = *first;
                *self = Self::Many(vec![first, loc]);
            }
            Self::Many(vec) => vec.push(loc),
        }
    }

    fn to_vec(&self) -> Vec<(BlockNumber, BlockHash, u64)> {
        match self {
            Self::One(loc) => vec![*loc],
            Self::Many(vec) => vec.clone(),
        }
    }

    /// Removes entries matching `block_hash`. Returns `true` if no locations remain.
    fn retain_not_block(&mut self, block_hash: &BlockHash) -> bool {
        match self {
            Self::One((_, bh, _)) => bh == block_hash,
            Self::Many(vec) => {
                vec.retain(|(_, bh, _)| bh != block_hash);
                match vec.len() {
                    0 => true,
                    1 => {
                        *self = Self::One(vec[0]);
                        false
                    }
                    _ => false,
                }
            }
        }
    }
}

/// In-memory overlay for not-yet-flushed block data. Consulted before disk by
/// every read of headers/bodies/numbers/receipts/codes/tx-locations.
///
/// Held behind `Arc<RwLock<BlockDataBuffer>>` in `Store`. Readers take a brief
/// shared read lock for O(1) lookups; staging and eviction mutate in place under
/// a brief write lock without cloning the buffer.
#[derive(Debug, Clone)]
pub struct BlockDataBuffer {
    by_hash: FxHashMap<BlockHash, BufferedEntry>,
    by_number: FxHashMap<BlockNumber, Vec<BlockHash>>,
    tx_index: FxHashMap<H256, TxLocations>,
    /// Content-addressed code introduced by buffered blocks, with the block
    /// number that introduced it (for eviction). Seeded: a deployer can grind its code hash
    /// into a chosen bucket (see `ethrex_common::seeded_hash`).
    codes: SeededHashMap<H256, (Code, BlockNumber)>,
    /// Hashes not yet known to be on disk, oldest first.
    unflushed: VecDeque<BlockHash>,
    /// Highest block number whose data is durably on disk.
    flushed_upto: BlockNumber,
}

impl Default for BlockDataBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockDataBuffer {
    pub fn new() -> Self {
        Self {
            by_hash: FxHashMap::default(),
            by_number: FxHashMap::default(),
            tx_index: FxHashMap::default(),
            codes: SeededHashMap::default(),
            unflushed: VecDeque::new(),
            flushed_upto: 0,
        }
    }

    /// Takes ownership of `block` and moves its header/body into the buffer (the
    /// caller hands ownership over the flush channel and drops it right after, so
    /// cloning would be pure waste).
    ///
    /// Returns `Some((block_hash, newly_inserted_code_hashes))` if the block was inserted,
    /// or `None` if it was already buffered (duplicate guard). The returned metadata lets
    /// callers roll back only newly staged entries if downstream persistence enqueue fails.
    pub fn insert(
        &mut self,
        block: Block,
        receipts: Vec<Receipt>,
        codes: Vec<(H256, Code)>,
    ) -> Option<(BlockHash, Vec<H256>)> {
        self.insert_verified(
            VerifiedBlockWithTxHashes::from_block(block),
            receipts,
            codes,
        )
    }

    /// Crate-private insertion path taking a [`VerifiedBlockWithTxHashes`] constructed either
    /// from a sealed [`ethrex_common::types::DecodedBlock`] or by hashing that exact block
    /// outside storage locks.
    pub(crate) fn insert_verified(
        &mut self,
        verified: VerifiedBlockWithTxHashes,
        receipts: Vec<Receipt>,
        codes: Vec<(H256, Code)>,
    ) -> Option<(BlockHash, Vec<H256>)> {
        let VerifiedBlockWithTxHashes { header, body } = verified;
        let hash = header.hash();
        let number = header.number;
        if self.by_hash.contains_key(&hash) {
            return None; // duplicate guard
        }
        debug_assert_eq!(body.tx_hashes().len(), body.transactions.len());
        for (index, &tx_hash) in body.tx_hashes().iter().enumerate() {
            let loc = (number, hash, index as u64);
            match self.tx_index.entry(tx_hash) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(TxLocations::One(loc));
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.get_mut().push(loc);
                }
            }
        }
        let mut inserted_codes = Vec::new();
        for (code_hash, code) in codes {
            if let std::collections::hash_map::Entry::Vacant(e) = self.codes.entry(code_hash) {
                e.insert((code, number));
                inserted_codes.push(code_hash);
            }
        }
        self.by_number.entry(number).or_default().push(hash);
        self.by_hash.insert(
            hash,
            BufferedEntry {
                block: Arc::new(BufferedBlock {
                    header,
                    body,
                    number,
                    receipts,
                }),
            },
        );
        self.unflushed.push_back(hash);
        Some((hash, inserted_codes))
    }

    /// Removes blocks and codes that were just staged by [`Self::insert`] when submitting
    /// the batch to the persist worker failed, without advancing `flushed_upto`.
    pub fn rollback_staged(&mut self, staged: &[(BlockHash, Vec<H256>)]) {
        for (h, code_hashes) in staged {
            if let Some(entry) = self.by_hash.remove(h) {
                let number = entry.block.number;
                if let Some(v) = self.by_number.get_mut(&number) {
                    v.retain(|x| x != h);
                    if v.is_empty() {
                        self.by_number.remove(&number);
                    }
                }
                for &tx_hash in entry.block.body.tx_hashes().iter() {
                    let empty = self
                        .tx_index
                        .get_mut(&tx_hash)
                        .is_some_and(|locs| locs.retain_not_block(h));
                    if empty {
                        self.tx_index.remove(&tx_hash);
                    }
                }
            }
            for code_hash in code_hashes {
                self.codes.remove(code_hash);
            }
        }
        self.unflushed.retain(|h| self.by_hash.contains_key(h));
    }

    pub fn get_header(&self, hash: &BlockHash) -> Option<BlockHeader> {
        self.by_hash.get(hash).map(|e| e.block.header.clone())
    }

    pub fn get_buffered_block(&self, hash: &BlockHash) -> Option<Arc<BufferedBlock>> {
        self.by_hash.get(hash).map(|e| Arc::clone(&e.block))
    }

    pub fn get_body(&self, hash: &BlockHash) -> Option<BlockBody> {
        self.by_hash
            .get(hash)
            .map(|e| e.block.body.cloned_body_seeded())
    }

    /// The transaction at `index` of a buffered block's body: `None` if the block
    /// is not buffered, `Some(None)` if its body has no such transaction.
    pub fn get_transaction(&self, hash: &BlockHash, index: usize) -> Option<Option<Transaction>> {
        self.by_hash
            .get(hash)
            .map(|e| e.block.body.cloned_transaction_seeded(index))
    }

    pub fn get_number(&self, hash: &BlockHash) -> Option<BlockNumber> {
        self.by_hash.get(hash).map(|e| e.block.number)
    }

    /// Returns the shared buffered block and its pre-verified transaction hashes when `hash` is
    /// currently buffered, allowing callers to clone header/body fields after releasing the
    /// buffer lock and avoiding re-encoding/rehashing transactions on post-FCU mempool eviction.
    pub fn get_buffered_block_with_tx_hashes(
        &self,
        hash: &BlockHash,
    ) -> Option<(Arc<BufferedBlock>, Arc<[H256]>)> {
        self.by_hash
            .get(hash)
            .map(|e| (Arc::clone(&e.block), Arc::clone(e.block.body.tx_hashes())))
    }

    pub fn get_receipt(&self, hash: &BlockHash, index: u64) -> Option<Receipt> {
        self.by_hash
            .get(hash)
            .and_then(|e| e.block.receipts.get(index as usize).cloned())
    }

    pub fn get_receipts(&self, hash: &BlockHash) -> Option<Vec<Receipt>> {
        self.by_hash.get(hash).map(|e| e.block.receipts.clone())
    }

    pub fn get_code(&self, code_hash: &H256) -> Option<Code> {
        self.codes.get(code_hash).map(|(c, _)| c.clone())
    }

    pub fn get_tx_locations(&self, tx_hash: &H256) -> Vec<(BlockNumber, BlockHash, u64)> {
        self.tx_index
            .get(tx_hash)
            .map(TxLocations::to_vec)
            .unwrap_or_default()
    }

    pub fn flushed_upto(&self) -> BlockNumber {
        self.flushed_upto
    }

    pub fn set_flushed_upto(&mut self, n: BlockNumber) {
        self.flushed_upto = self.flushed_upto.max(n);
    }

    /// All unflushed blocks, ascending by number (deterministic flush order).
    pub fn flushable(&self) -> Vec<Arc<BufferedBlock>> {
        let mut out: Vec<Arc<BufferedBlock>> = self
            .unflushed
            .iter()
            .filter_map(|h| self.by_hash.get(h).map(|e| Arc::clone(&e.block)))
            .collect();
        out.sort_by_key(|b| b.number);
        out
    }

    /// Like [`Self::flushable`], also returning each block's paired verified transaction hashes
    /// so the disk flusher avoids re-encoding or consulting caller-writable `cached_canonical`
    /// cells (splicing any pre-encoded bytes carried on `BufferedBlock::body`).
    pub(crate) fn flushable_with_tx_hashes(&self) -> Vec<(Arc<BufferedBlock>, Arc<[H256]>)> {
        let mut out = self
            .unflushed
            .iter()
            .filter_map(|h| {
                self.by_hash
                    .get(h)
                    .map(|e| (Arc::clone(&e.block), Arc::clone(e.block.body.tx_hashes())))
            })
            .collect::<Vec<_>>();
        out.sort_by_key(|(b, _)| b.number);
        out
    }

    /// Codes introduced by the given block hashes (for the flush write tx).
    pub fn codes_for(&self, hashes: &[BlockHash]) -> Vec<(H256, Code)> {
        let numbers: FxHashSet<BlockNumber> =
            hashes.iter().filter_map(|h| self.get_number(h)).collect();
        self.codes
            .iter()
            .filter(|(_, (_, n))| numbers.contains(n))
            .map(|(h, (c, _))| (*h, c.clone()))
            .collect()
    }

    /// Drop buffered data for the exact blocks and content-addressed codes that were
    /// committed to disk, and advance the durable marker.
    ///
    /// Evicting by exact hash rather than `number <= new_flushed_upto` keeps concurrent
    /// staging safe even when a reorg sibling at the same block number is inserted while a
    /// flush is committing.
    pub fn evict_flushed_blocks(
        &mut self,
        flushed_hashes: &[BlockHash],
        flushed_code_hashes: &[H256],
        new_flushed_upto: BlockNumber,
    ) {
        self.set_flushed_upto(new_flushed_upto);
        for h in flushed_hashes {
            if let Some(entry) = self.by_hash.remove(h) {
                let number = entry.block.number;
                if let Some(v) = self.by_number.get_mut(&number) {
                    v.retain(|x| x != h);
                    if v.is_empty() {
                        self.by_number.remove(&number);
                    }
                }
                for &tx_hash in entry.block.body.tx_hashes().iter() {
                    let empty = self
                        .tx_index
                        .get_mut(&tx_hash)
                        .is_some_and(|locs| locs.retain_not_block(h));
                    if empty {
                        self.tx_index.remove(&tx_hash);
                    }
                }
            }
        }
        self.unflushed.retain(|h| self.by_hash.contains_key(h));
        for code_hash in flushed_code_hashes {
            self.codes.remove(code_hash);
        }
    }

    /// Drop all buffered data for blocks with number <= `new_flushed_upto` and
    /// advance the durable marker. Called only after the disk write committed.
    pub fn evict_flushed(&mut self, new_flushed_upto: BlockNumber) {
        let drop_hashes: Vec<BlockHash> = self
            .by_hash
            .iter()
            .filter(|(_, entry)| entry.block.number <= new_flushed_upto)
            .map(|(h, _)| *h)
            .collect();
        let drop_codes: Vec<H256> = self
            .codes
            .iter()
            .filter(|(_, (_, n))| *n <= new_flushed_upto)
            .map(|(h, _)| *h)
            .collect();
        self.evict_flushed_blocks(&drop_hashes, &drop_codes, new_flushed_upto);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{Block, BlockBody, BlockHeader, LegacyTransaction, Transaction};

    fn dummy_block(number: BlockNumber, nonce: u64, txs: Vec<Transaction>) -> Block {
        let header = BlockHeader {
            number,
            nonce,
            ..Default::default()
        };
        let body = BlockBody {
            transactions: txs,
            ..Default::default()
        };
        Block::new(header, body)
    }

    #[test]
    fn evict_flushed_blocks_preserves_same_height_reorg_sibling() {
        let tx = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 7,
            ..Default::default()
        });
        let tx_hash = tx.hash(&NativeCrypto);
        let block_a = dummy_block(10, 1, vec![tx.clone()]);
        let block_b = dummy_block(10, 2, vec![tx]);
        let hash_a = block_a.hash();
        let hash_b = block_b.hash();
        let code_a = H256::from_low_u64_be(0xAA);
        let code_b = H256::from_low_u64_be(0xBB);

        let mut buf = BlockDataBuffer::new();
        buf.insert(block_a, vec![], vec![(code_a, Code::default())]);
        buf.insert(block_b, vec![], vec![(code_b, Code::default())]);

        assert_eq!(buf.get_tx_locations(&tx_hash).len(), 2);

        // Evict only block_a + code_a (simulating concurrent staging of reorg sibling block_b).
        buf.evict_flushed_blocks(&[hash_a], &[code_a], 10);

        assert!(buf.get_header(&hash_a).is_none());
        assert!(buf.get_header(&hash_b).is_some());
        assert!(buf.get_code(&code_a).is_none());
        assert!(buf.get_code(&code_b).is_some());
        assert_eq!(buf.get_tx_locations(&tx_hash), vec![(10, hash_b, 0)]);
    }

    #[test]
    fn rollback_staged_removes_only_newly_inserted_entries() {
        let tx = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 9,
            ..Default::default()
        });
        let tx_hash = tx.hash(&NativeCrypto);
        let existing_block = dummy_block(5, 1, vec![tx.clone()]);
        let failed_block = dummy_block(6, 2, vec![tx]);
        let existing_hash = existing_block.hash();
        let failed_hash = failed_block.hash();
        let shared_code = H256::from_low_u64_be(0xCC);
        let new_code = H256::from_low_u64_be(0xDD);

        let mut buf = BlockDataBuffer::new();
        buf.insert(existing_block, vec![], vec![(shared_code, Code::default())]);
        let staged = buf
            .insert(
                failed_block,
                vec![],
                vec![(shared_code, Code::default()), (new_code, Code::default())],
            )
            .expect("inserted");

        buf.rollback_staged(&[staged]);

        assert!(buf.get_header(&failed_hash).is_none());
        assert!(buf.get_code(&new_code).is_none());
        // Pre-existing block, shared code, and tx location remain intact.
        assert!(buf.get_header(&existing_hash).is_some());
        assert!(buf.get_code(&shared_code).is_some());
        assert_eq!(buf.get_tx_locations(&tx_hash), vec![(5, existing_hash, 0)]);
        assert_eq!(buf.flushed_upto(), 0);
    }

    #[test]
    fn verified_from_block_normalizes_stale_tx_canonical_cache() {
        use ethrex_common::types::EIP1559Transaction;
        use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 1,
            ..Default::default()
        });
        // Prime public canonical/hash caches before mutating fields in place.
        let old_hash = tx.hash(&NativeCrypto);
        let _old_rlp = tx.encode_to_vec();
        if let Transaction::EIP1559Transaction(inner) = &mut tx {
            inner.nonce = 42;
        }

        let expected = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 42,
            ..Default::default()
        });
        let expected_hash = expected.hash(&NativeCrypto);
        assert_ne!(old_hash, expected_hash);

        let block = dummy_block(12, 1, vec![tx]);
        let verified = VerifiedBlockWithTxHashes::from_block(block);
        assert_eq!(verified.body.tx_hashes().as_ref(), &[expected_hash]);
        assert_eq!(
            verified.body.transactions[0].hash(&NativeCrypto),
            expected_hash
        );
        // P2-5: Even if a consumer inspects the shared `Arc<BufferedBlock>` via
        // `get_buffered_block` and pokes a poisoned `cached_canonical` onto an unseeded typed tx,
        // verified body serialization ignores it and stays in lockstep with `tx_hashes`.
        let block_hash = verified.hash();
        let mut buf = BlockDataBuffer::new();
        buf.insert_verified(verified, vec![], vec![]);
        let shared = buf.get_buffered_block(&block_hash).unwrap();
        if let Transaction::EIP1559Transaction(ref inner) = shared.body.transactions[0] {
            let _ = inner.cached_canonical.set(vec![0x02, 0xc0]);
            let _ = inner.inner_hash.set(H256::repeat_byte(0xaa));
            let _ = inner
                .sender_cache
                .set(ethrex_common::Address::repeat_byte(0xbb));
        }
        assert_eq!(
            shared.body.transactions[0].hash(&NativeCrypto),
            expected_hash,
            "shared BufferedBlock transaction hash must ignore caller-poked inner_hash"
        );
        assert_eq!(
            shared.body.transactions[0].encode_to_vec(),
            expected.encode_to_vec(),
            "shared BufferedBlock transaction encoding must ignore caller-poked cached_canonical"
        );
        let read_tx = buf
            .get_transaction(&block_hash, 0)
            .expect("buffered block")
            .expect("tx 0");
        assert!(
            !read_tx.is_verified_digest_uncached(),
            "get_transaction must lazily seed inline snapshot digest from verified tx_hashes"
        );
        assert_eq!(
            read_tx.hash(&NativeCrypto),
            expected_hash,
            "get_transaction must agree with the verified tx_index even after public-cell pokes"
        );
        assert_eq!(
            read_tx.encode_to_vec(),
            expected.encode_to_vec(),
            "get_transaction encoding must ignore caller-poked cached_canonical"
        );
        let read_body = buf.get_body(&block_hash).expect("buffered body");
        assert_eq!(
            read_body.transactions[0].hash(&NativeCrypto),
            expected_hash,
            "get_body must agree with the verified tx_index even after public-cell pokes"
        );
        let flushable = buf.flushable_with_tx_hashes();
        let (flushed_block, flushed_hashes) = &flushable[0];
        assert_eq!(flushed_hashes.as_ref(), &[expected_hash]);
        assert!(
            flushed_block.body.has_preencoded(),
            "sealed typed-tx import should carry deferred canonical bytes for zero-reencode flush"
        );
        let encoded_body = flushed_block.body.encode_verified_to_vec();
        assert_eq!(
            encoded_body,
            flushed_block.body.body().encode_verified_to_vec(),
            "deferred verified body encoding must match encode_verified_to_vec byte-for-byte"
        );
        let decoded_body = BlockBody::decode(&encoded_body).expect("decode body");
        assert_eq!(decoded_body.transactions[0].nonce(), 42);
        assert_eq!(
            decoded_body.transactions[0].hash(&NativeCrypto),
            expected_hash
        );
        // Also verify `BlockBody::encode_verified_to_vec` itself ignores the poisoned cache.
        let direct_body = BlockBody::decode(&flushed_block.body.body().encode_verified_to_vec())
            .expect("decode direct body");
        assert_eq!(direct_body.transactions[0].nonce(), 42);
    }
}
