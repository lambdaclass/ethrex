//! Verified history read from local files, for a node to execute instead of downloading it.
//!
//! A [`HistoricalBlockSource`] hands out batches of consecutive blocks whose bodies it checked
//! against their headers. Whoever executes them checks that each batch continues the chain it
//! builds on (see [`VerifiedHistoricalBatch::builds_on`]), and that the blocks are the history
//! of the chain followed: files that check out on their own may be of any chain, so unless the
//! source says otherwise ([`HistoricalBlockSource::is_authenticated`]) a hash the chain is
//! known to have must lead down to them first
//! ([`HistoricalBlockSource::header_links`]). Execution checks everything else, as for any
//! block.

use ethrex_common::{
    H256,
    types::{Block, BlockHeader, BlockNumber},
};

/// What can go wrong reading history.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// The source could not read or verify the blocks asked for.
    #[error("{0}")]
    Source(String),
    /// The blocks are not one chain of consecutive blocks.
    #[error("history block {number} does not follow the block before it")]
    NotAChain { number: BlockNumber },
    /// A batch with no block.
    #[error("history batch holds no block")]
    Empty,
}

/// Consecutive blocks from a [`HistoricalBlockSource`], each the child of the one before:
/// blocks `first_block..=last_block`, building on `parent_hash`, the last one hashing to
/// `last_hash`. Only built through [`Self::new`], which checks that.
#[derive(Debug, Clone)]
pub struct VerifiedHistoricalBatch {
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    /// The parent hash of the first block.
    pub parent_hash: H256,
    /// The hash of the last block.
    pub last_hash: H256,
    blocks: Vec<Block>,
}

impl VerifiedHistoricalBatch {
    /// The batch of `blocks`, if they are at least one and each is numbered one above the
    /// block before it and names it as its parent.
    pub fn new(blocks: Vec<Block>) -> Result<Self, HistoryError> {
        let (Some(first), Some(last)) = (blocks.first(), blocks.last()) else {
            return Err(HistoryError::Empty);
        };
        if let Some(pair) = blocks.windows(2).find(|pair| {
            pair[0].header.number.checked_add(1) != Some(pair[1].header.number)
                || pair[1].header.parent_hash != pair[0].hash()
        }) {
            return Err(HistoryError::NotAChain {
                number: pair[1].header.number,
            });
        }
        Ok(Self {
            first_block: first.header.number,
            last_block: last.header.number,
            parent_hash: first.header.parent_hash,
            last_hash: last.hash(),
            blocks,
        })
    }

    /// Whether the batch continues block `number` with hash `hash`: its first block is the
    /// one after it, and names it as its parent.
    pub fn builds_on(&self, number: BlockNumber, hash: H256) -> bool {
        number.checked_add(1) == Some(self.first_block) && self.parent_hash == hash
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn into_blocks(self) -> Vec<Block> {
        self.blocks
    }
}

/// Blocks of history a node executes from local files rather than download.
///
/// A source checks every block's body against its header as it reads it (the transactions,
/// ommers and withdrawals roots): execution does not check it again.
pub trait HistoricalBlockSource: Send {
    /// Whether every block the source gives is checked against roots its user trusts, which
    /// makes it known history whatever else is known of the chain.
    fn is_authenticated(&self) -> bool;

    /// The last block of the history the source holds without a gap from block `from` on,
    /// with its hash; `None` when the source does not hold block `from`.
    ///
    /// With `max_block`, the search ends at the file that holds that block: no file after it is
    /// opened. The block returned may then still be above `max_block`, up to that file's last.
    fn reach_from(
        &mut self,
        from: BlockNumber,
        max_block: Option<BlockNumber>,
    ) -> Result<Option<(BlockNumber, H256)>, HistoryError>;

    /// The header of block `number`, which must lie within what [`Self::reach_from`] reported,
    /// as whoever needs to know a block before its turn to execute reads it: no body is read.
    fn header(&mut self, number: BlockNumber) -> Result<BlockHeader, HistoryError>;

    /// Checks from the headers alone that blocks `first..=last`, which must lie within what
    /// [`Self::reach_from`] reported, are one chain, each the child of the one before. Returns
    /// the parent hash of block `first` and the hash of block `last`.
    fn header_links(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<(H256, H256), HistoryError>;

    /// Blocks `first..=last`, which must lie within what [`Self::reach_from`] reported.
    fn read_verified(
        &mut self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<VerifiedHistoricalBatch, HistoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::BlockBody;

    fn chain(count: u64) -> Vec<Block> {
        let mut blocks: Vec<Block> = Vec::new();
        for number in 1..=count {
            let parent_hash = blocks
                .last()
                .map_or(H256::repeat_byte(0x11), |block| block.hash());
            blocks.push(Block::new(
                BlockHeader {
                    number,
                    parent_hash,
                    ..Default::default()
                },
                BlockBody::default(),
            ));
        }
        blocks
    }

    /// A batch SHALL describe its ends and the block it builds on, and SHALL refuse blocks
    /// that are none, skip a number, or do not name the block before them as their parent.
    #[test]
    fn a_batch_is_one_chain_of_consecutive_blocks() {
        let blocks = chain(4);
        let batch = VerifiedHistoricalBatch::new(blocks.clone()).expect("a chain");
        assert_eq!((batch.first_block, batch.last_block), (1, 4));
        assert_eq!(batch.parent_hash, H256::repeat_byte(0x11));
        assert_eq!(batch.last_hash, blocks[3].hash());
        assert!(batch.builds_on(0, H256::repeat_byte(0x11)));
        assert!(!batch.builds_on(0, H256::repeat_byte(0x12)));
        assert!(!batch.builds_on(1, H256::repeat_byte(0x11)));

        assert!(matches!(
            VerifiedHistoricalBatch::new(Vec::new()),
            Err(HistoryError::Empty)
        ));
        let skipping = vec![blocks[0].clone(), blocks[2].clone()];
        assert!(matches!(
            VerifiedHistoricalBatch::new(skipping),
            Err(HistoryError::NotAChain { number: 3 })
        ));
        let mut orphan = blocks;
        orphan[2] = Block::new(
            BlockHeader {
                number: 3,
                parent_hash: H256::repeat_byte(0x22),
                ..Default::default()
            },
            BlockBody::default(),
        );
        assert!(matches!(
            VerifiedHistoricalBatch::new(orphan),
            Err(HistoryError::NotAChain { number: 3 })
        ));
    }
}
