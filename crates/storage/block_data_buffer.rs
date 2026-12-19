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
    pub block: Arc<Block>,
    pub number: BlockNumber,
    pub receipts: Vec<Receipt>,
}

impl BufferedBlock {
    #[inline]
    pub fn header(&self) -> &BlockHeader {
        &self.block.header
    }

    #[inline]
    pub fn body(&self) -> &BlockBody {
        &self.block.body
    }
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
    by_hash: FxHashMap<BlockHash, Arc<BufferedBlock>>,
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
    /// Settles which retention a flush writes its blocks under: a flush holds it shared from
    /// reading the database's chain history retention until its write lands, and naming the
    /// retention's first proof-of-stake block holds it alone (see
    /// [`Self::retention_lock`]).
    retention: Arc<std::sync::RwLock<()>>,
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
            retention: Arc::new(std::sync::RwLock::new(())),
        }
    }

    /// Stages `block` (owned `Block` or shared `Arc<Block>`) into the buffer without cloning its
    /// header/body, even when background readers (e.g. cancellable early ECDSA recovery or a
    /// winding-down warmer) still hold an `Arc<Block>` clone.
    ///
    /// Returns `Some((block_hash, newly_inserted_code_hashes))` if the block was inserted,
    /// or `None` if it was already buffered (duplicate guard). The returned metadata lets
    /// callers roll back only newly staged entries if downstream persistence enqueue fails.
    pub fn insert(
        &mut self,
        block: impl Into<Arc<Block>>,
        receipts: Vec<Receipt>,
        codes: Vec<(H256, Code)>,
    ) -> Option<(BlockHash, Vec<H256>)> {
        let block: Arc<Block> = block.into();
        let hash = block.hash();
        let number = block.header.number;
        if self.by_hash.contains_key(&hash) {
            return None; // duplicate guard
        }
        self.tx_index.reserve(block.body.transactions.len());
        for (index, tx) in block.body.transactions.iter().enumerate() {
            let loc = (number, hash, index as u64);
            match self.tx_index.entry(tx.hash(&NativeCrypto)) {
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
            Arc::new(BufferedBlock {
                block,
                number,
                receipts,
            }),
        );
        self.unflushed.push_back(hash);
        Some((hash, inserted_codes))
    }

    /// Removes blocks and codes that were just staged by [`Self::insert`] when submitting
    /// the batch to the persist worker failed, without advancing `flushed_upto`.
    pub fn rollback_staged(&mut self, staged: &[(BlockHash, Vec<H256>)]) {
        for (h, code_hashes) in staged {
            if let Some(b) = self.by_hash.remove(h) {
                if let Some(v) = self.by_number.get_mut(&b.number) {
                    v.retain(|x| x != h);
                    if v.is_empty() {
                        self.by_number.remove(&b.number);
                    }
                }
                for tx in b.body().transactions.iter() {
                    let tx_hash = tx.hash(&NativeCrypto);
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
        self.by_hash.get(hash).map(|b| b.header().clone())
    }

    pub fn get_buffered_block(&self, hash: &BlockHash) -> Option<Arc<BufferedBlock>> {
        self.by_hash.get(hash).cloned()
    }

    pub fn get_body(&self, hash: &BlockHash) -> Option<BlockBody> {
        self.by_hash.get(hash).map(|b| b.body().clone())
    }

    /// The transaction at `index` of a buffered block's body: `None` if the block
    /// is not buffered, `Some(None)` if its body has no such transaction.
    pub fn get_transaction(&self, hash: &BlockHash, index: usize) -> Option<Option<Transaction>> {
        self.by_hash
            .get(hash)
            .map(|b| b.body().transactions.get(index).cloned())
    }

    pub fn get_number(&self, hash: &BlockHash) -> Option<BlockNumber> {
        self.by_hash.get(hash).map(|b| b.number)
    }

    pub fn get_receipt(&self, hash: &BlockHash, index: u64) -> Option<Receipt> {
        self.by_hash
            .get(hash)
            .and_then(|b| b.receipts.get(index as usize).cloned())
    }

    pub fn get_receipts(&self, hash: &BlockHash) -> Option<Vec<Receipt>> {
        self.by_hash.get(hash).map(|b| b.receipts.clone())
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

    /// Lower or reset the buffered flush watermark directly (used only on startup rewind /
    /// re-anchoring so a subsequent flush never rewrites a stale pre-rewind height back to disk).
    pub fn reset_flushed_upto(&mut self, n: BlockNumber) {
        self.flushed_upto = n;
    }

    /// The lock that keeps the retention a flush read in force until its write lands. A flush
    /// reads the retention, encodes its blocks for it and commits them; a retention recorded
    /// in between would leave blocks written for the old one, such as payloads kept for good
    /// below the first proof-of-stake block, that nothing deletes later. Flushes hold it
    /// shared, so they do not wait on one another; recording a retention holds it alone.
    /// Held apart from the buffer's own lock, which a flush takes again to evict.
    pub fn retention_lock(&self) -> Arc<std::sync::RwLock<()>> {
        self.retention.clone()
    }

    /// Number of buffered blocks currently waiting to be flushed to disk.
    pub fn unflushed_len(&self) -> usize {
        self.unflushed.len()
    }

    /// All unflushed blocks, ascending by number (deterministic flush order).
    pub fn flushable(&self) -> Vec<Arc<BufferedBlock>> {
        let mut out: Vec<Arc<BufferedBlock>> = self
            .unflushed
            .iter()
            .filter_map(|h| self.by_hash.get(h).cloned())
            .collect();
        out.sort_by_key(|b| b.number);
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
            if let Some(b) = self.by_hash.remove(h) {
                if let Some(v) = self.by_number.get_mut(&b.number) {
                    v.retain(|x| x != h);
                    if v.is_empty() {
                        self.by_number.remove(&b.number);
                    }
                }
                for tx in b.body().transactions.iter() {
                    let tx_hash = tx.hash(&NativeCrypto);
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

    /// Drops `hashes` without writing them, for blocks whose execution is taken back: their
    /// headers and bodies are on disk already.
    ///
    /// A code is held once, for the first block that brought it, and another buffered block
    /// may count on that one, so the codes stay for the next flush while there is any.
    pub fn discard_blocks(&mut self, hashes: &[BlockHash]) {
        self.evict_flushed_blocks(hashes, &[], self.flushed_upto);
        let Some(&next_flushed) = self.by_number.keys().next() else {
            self.codes.clear();
            return;
        };
        for (_, number) in self.codes.values_mut() {
            if !self.by_number.contains_key(number) {
                *number = next_flushed;
            }
        }
    }

    /// Drop all buffered data for blocks with number <= `new_flushed_upto` and
    /// advance the durable marker. Called only after the disk write committed.
    pub fn evict_flushed(&mut self, new_flushed_upto: BlockNumber) {
        let drop_hashes: Vec<BlockHash> = self
            .by_hash
            .iter()
            .filter(|(_, b)| b.number <= new_flushed_upto)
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
    fn discard_blocks_keeps_every_code_while_another_block_may_need_it() {
        let block_a = dummy_block(10, 1, vec![]);
        let block_b = dummy_block(11, 2, vec![]);
        let (hash_a, hash_b) = (block_a.hash(), block_b.hash());
        // Brought by both blocks, and held for the first one only.
        let code = H256::from_low_u64_be(0xAA);

        let mut buf = BlockDataBuffer::new();
        buf.insert(block_a, vec![], vec![(code, Code::default())]);
        buf.insert(block_b, vec![], vec![(code, Code::default())]);

        buf.discard_blocks(&[hash_a]);
        assert!(buf.get_header(&hash_a).is_none());
        let flushable: Vec<_> = buf.flushable().iter().map(|b| b.block.hash()).collect();
        assert_eq!(flushable, [hash_b]);
        assert_eq!(buf.codes_for(&flushable).len(), 1);

        buf.discard_blocks(&[hash_b]);
        assert!(buf.flushable().is_empty());
        assert!(buf.get_code(&code).is_none());
        assert_eq!(buf.flushed_upto(), 0);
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
    fn insert_accepts_shared_arc_block_without_unwrapping() {
        let tx = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 42,
            ..Default::default()
        });
        let tx_hash = tx.hash(&NativeCrypto);
        let block = Arc::new(dummy_block(12, 3, vec![tx]));
        let block_hash = block.hash();
        let background_clone = Arc::clone(&block);

        let mut buf = BlockDataBuffer::new();
        // Even while `background_clone` holds a strong reference (e.g. early ECDSA recovery or
        // winding-down warmer), `insert` stages `Arc<Block>` zero-copy without `Arc::try_unwrap`.
        let staged = buf
            .insert(Arc::clone(&block), vec![], vec![])
            .expect("inserted");
        assert_eq!(staged.0, block_hash);
        let buffered = buf.get_buffered_block(&block_hash).expect("buffered");
        assert!(
            Arc::ptr_eq(&buffered.block, &background_clone),
            "BlockDataBuffer must store the shared Arc<Block> without cloning"
        );
        assert_eq!(buf.get_tx_locations(&tx_hash), vec![(12, block_hash, 0)]);
    }
}
