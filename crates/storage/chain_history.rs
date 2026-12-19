//! What a database keeps of the chain's history: which blocks' payloads (bodies, receipts and
//! transaction locations) stay on disk for good, and how the payloads of blocks executed but
//! not kept wait, in [`FULLSYNC_REPLAY`](crate::api::tables::FULLSYNC_REPLAY), until no
//! recovery can execute those blocks again.
//!
//! A database that keeps the payloads only from the first proof-of-stake block on still
//! executes every block from genesis, and keeps every block's header and state (and, with an
//! archive, every block's state history). A block before that one has its body and receipts
//! written to the replay table instead of the permanent tables, in the same write that stores
//! its header. They are read from there while it holds them: crash recovery re-executes the
//! blocks above the state on disk, and a block's ommer checks read up to
//! [`REPLAY_ANCESTRY_OVERLAP`] ancestors' bodies. Once a block can no longer be executed again,
//! the rows up to it are deleted in the write of a later commit (see
//! [`replay_discard_through`]); once that reaches the block before the first proof-of-stake
//! block, the table is empty for good.

use ethrex_common::{
    H256,
    types::{BlockHeader, BlockNumber},
};

use crate::error::StoreError;

/// Which blocks' payloads a database keeps for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChainHistoryRetention {
    /// Every block's.
    #[default]
    All,
    /// The genesis block's and those of every block from `first_pos_block`, the first
    /// proof-of-stake block, on. The payloads of the blocks between them are kept only while a
    /// recovery may execute those blocks again.
    PostMerge { first_pos_block: BlockNumber },
}

impl ChainHistoryRetention {
    /// Whether block `number`'s payload goes to the replay table rather than the permanent
    /// tables. Never the genesis block's.
    pub fn replays_only(&self, number: BlockNumber) -> bool {
        match self {
            Self::All => false,
            Self::PostMerge { first_pos_block } => number > 0 && number < *first_pos_block,
        }
    }
}

/// The retention a database records, in its chain data. A database that records none keeps
/// every block's payload ([`ChainHistoryRetention::All`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedChainHistory {
    /// Post-Merge retention was asked for and the first proof-of-stake block is not known
    /// yet. Blocks are kept whole until it is.
    PostMergePending,
    /// Post-Merge retention from `first_pos_block` on.
    PostMerge { first_pos_block: BlockNumber },
    /// Post-Merge retention was asked for, but by the time `first_pos_block` was known the
    /// database already kept blocks before it whole, the chain having had no proof-of-stake
    /// block yet: it keeps every block's payload, so that what it holds and the history bounds
    /// it reports never disagree.
    PostMergeDeclined { first_pos_block: BlockNumber },
}

/// Record tag of [`RecordedChainHistory::PostMergePending`].
const PENDING_TAG: u8 = 0x01;
/// Record tag of [`RecordedChainHistory::PostMerge`], followed by the block (`u64`, big-endian).
const POST_MERGE_TAG: u8 = 0x02;
/// Record tag of [`RecordedChainHistory::PostMergeDeclined`], followed by the block (`u64`,
/// big-endian).
const POST_MERGE_DECLINED_TAG: u8 = 0x03;

impl RecordedChainHistory {
    /// What the database keeps under this record.
    pub fn retention(&self) -> ChainHistoryRetention {
        match self {
            Self::PostMergePending | Self::PostMergeDeclined { .. } => ChainHistoryRetention::All,
            Self::PostMerge { first_pos_block } => ChainHistoryRetention::PostMerge {
                first_pos_block: *first_pos_block,
            },
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let (tag, first_pos_block) = match self {
            Self::PostMergePending => return vec![PENDING_TAG],
            Self::PostMerge { first_pos_block } => (POST_MERGE_TAG, first_pos_block),
            Self::PostMergeDeclined { first_pos_block } => {
                (POST_MERGE_DECLINED_TAG, first_pos_block)
            }
        };
        let mut bytes = Vec::with_capacity(9);
        bytes.push(tag);
        bytes.extend_from_slice(&first_pos_block.to_be_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let block = |number: &[u8]| {
            <[u8; 8]>::try_from(number)
                .map(BlockNumber::from_be_bytes)
                .map_err(|_| {
                    StoreError::Custom(format!(
                        "malformed chain history retention record: {} bytes",
                        bytes.len()
                    ))
                })
        };
        match bytes {
            [PENDING_TAG] => Ok(Self::PostMergePending),
            [POST_MERGE_TAG, number @ ..] => Ok(Self::PostMerge {
                first_pos_block: block(number)?,
            }),
            [POST_MERGE_DECLINED_TAG, number @ ..] => Ok(Self::PostMergeDeclined {
                first_pos_block: block(number)?,
            }),
            _ => Err(StoreError::Custom(format!(
                "unknown chain history retention record {bytes:02x?}"
            ))),
        }
    }
}

/// Checks that `first` is the first proof-of-stake block, built on `parent`: it has no
/// difficulty (EIP-3675 sets every block's from the transition on to zero), its parent has
/// some, and it names its parent's hash. The reason it is not, otherwise.
pub fn check_first_pos_block(parent: &BlockHeader, first: &BlockHeader) -> Result<(), String> {
    if !first.difficulty.is_zero() || parent.difficulty.is_zero() {
        return Err(format!(
            "block {} has difficulty {} after a parent with difficulty {}",
            first.number, first.difficulty, parent.difficulty
        ));
    }
    let parent_hash = parent.hash();
    if first.number != parent.number.wrapping_add(1) || first.parent_hash != parent_hash {
        return Err(format!(
            "block {} names parent {:#x}, but block {} is {parent_hash:#x}",
            first.number, first.parent_hash, parent.number
        ));
    }
    Ok(())
}

/// Ancestors below a block whose bodies its ommer checks read: its parent and the six blocks
/// before it, as many generations back as an ommer may be. Replay rows are kept this far below
/// any block a recovery may execute.
pub const REPLAY_ANCESTRY_OVERLAP: u64 = 7;

/// Fewest blocks whose rows a commit deletes at once, but for the last rows left. A deletion
/// syncs the database log and adds a range tombstone to the table, and bulk execution without
/// an archive commits block by block.
pub(crate) const REPLAY_PRUNE_BLOCKS: u64 = 64;

/// The layout version a replay row starts with.
const REPLAY_ROW_VERSION: u8 = 1;
/// Bytes a replay row holds before the body: its version and the body's length.
const REPLAY_ROW_HEADER_LEN: usize = 1 + 4;

/// Key of block `hash`'s replay row at height `number`.
pub(crate) fn replay_key(number: BlockNumber, hash: H256) -> [u8; 40] {
    let mut key = [0u8; 40];
    key[..8].copy_from_slice(&number.to_be_bytes());
    key[8..].copy_from_slice(hash.as_bytes());
    key
}

/// The height of the block a replay row's `key` names.
pub(crate) fn replay_key_number(key: &[u8]) -> Result<BlockNumber, StoreError> {
    key.split_first_chunk::<8>()
        .map(|(number, _)| BlockNumber::from_be_bytes(*number))
        .ok_or_else(|| {
            StoreError::Custom(format!("malformed replay row key of {} bytes", key.len()))
        })
}

/// Lowest key of a replay row above block `number`: a range deletion from the table's first
/// key up to this one, exclusive, removes the rows of every block up to `number`.
pub(crate) fn replay_key_above(number: BlockNumber) -> [u8; 8] {
    number.saturating_add(1).to_be_bytes()
}

/// A replay row holding an encoded `body` and a block's encoded receipts (a [`RECEIPTS_V3`]
/// value), `None` for a block with none.
///
/// [`RECEIPTS_V3`]: crate::api::tables::RECEIPTS_V3
pub(crate) fn encode_replay_row(
    body: &[u8],
    receipts: Option<&[u8]>,
) -> Result<Vec<u8>, StoreError> {
    let body_len = u32::try_from(body.len()).map_err(|_| {
        StoreError::Custom(format!(
            "a body of {} bytes does not fit a replay row",
            body.len()
        ))
    })?;
    let receipts = receipts.unwrap_or_default();
    let mut row = Vec::with_capacity(REPLAY_ROW_HEADER_LEN + body.len() + receipts.len());
    row.push(REPLAY_ROW_VERSION);
    row.extend_from_slice(&body_len.to_be_bytes());
    row.extend_from_slice(body);
    row.extend_from_slice(receipts);
    Ok(row)
}

/// The encoded body and the encoded receipts a replay row holds; the receipts are empty for
/// a block with none.
pub(crate) fn decode_replay_row(row: &[u8]) -> Result<(&[u8], &[u8]), StoreError> {
    let malformed = || StoreError::Custom(format!("malformed replay row of {} bytes", row.len()));
    let (header, rest) = row
        .split_at_checked(REPLAY_ROW_HEADER_LEN)
        .ok_or_else(malformed)?;
    let (version, body_len) = header.split_first().ok_or_else(malformed)?;
    if *version != REPLAY_ROW_VERSION {
        return Err(StoreError::Custom(format!(
            "replay row of layout {version}, expected {REPLAY_ROW_VERSION}"
        )));
    }
    let body_len = <[u8; 4]>::try_from(body_len).map_err(|_| malformed())?;
    let body_len = usize::try_from(u32::from_be_bytes(body_len)).map_err(|_| malformed())?;
    rest.split_at_checked(body_len).ok_or_else(malformed)
}

/// Where the chain stands when a commit may delete replay rows: every bound a recovery could
/// execute blocks above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplayPruneBounds {
    /// The first proof-of-stake block: no block from it on has a replay row.
    pub first_pos_block: BlockNumber,
    /// The block whose state the disk durably holds: a restart re-executes the blocks above it.
    pub disk_edge: BlockNumber,
    /// The canonical head.
    pub head: BlockNumber,
    /// The highest block no reorg can unwind.
    pub irreversible: BlockNumber,
    /// The lowest block whose state a reorg can still go back to, to execute the blocks above
    /// it again.
    pub reorg_floor: BlockNumber,
    /// The highest block whose row is already gone, if any is.
    pub pruned_through: Option<BlockNumber>,
}

/// The highest block whose replay row a commit should delete: [`REPLAY_ANCESTRY_OVERLAP`]
/// blocks below the lowest of the bounds, and never past the block before the first
/// proof-of-stake block. `None` until that is [`REPLAY_PRUNE_BLOCKS`] blocks past the rows
/// already gone, or leaves none, and once they all are.
pub(crate) fn replay_discard_through(bounds: &ReplayPruneBounds) -> Option<BlockNumber> {
    let last_replayed = bounds.first_pos_block.checked_sub(1)?;
    let safe = bounds
        .disk_edge
        .min(bounds.head)
        .min(bounds.irreversible)
        .min(bounds.reorg_floor);
    let discard_through = last_replayed.min(safe.checked_sub(REPLAY_ANCESTRY_OVERLAP)?);
    // The genesis block never has a row.
    let rows = discard_through.saturating_sub(bounds.pruned_through.unwrap_or(0));
    let due = if discard_through == last_replayed {
        rows > 0
    } else {
        rows >= REPLAY_PRUNE_BLOCKS
    };
    due.then_some(discard_through)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::U256;

    /// The first proof-of-stake block SHALL have no difficulty and build, by number and hash,
    /// on a block with some.
    #[test]
    fn the_first_pos_block_is_checked_against_its_parent() {
        let parent = BlockHeader {
            number: 9,
            difficulty: U256::from(2),
            ..Default::default()
        };
        let first = BlockHeader {
            number: 10,
            parent_hash: parent.hash(),
            ..Default::default()
        };
        assert_eq!(check_first_pos_block(&parent, &first), Ok(()));
        let after = BlockHeader {
            number: 11,
            parent_hash: first.hash(),
            ..Default::default()
        };
        assert!(check_first_pos_block(&first, &after).is_err());
        for wrong in [
            BlockHeader {
                difficulty: U256::one(),
                ..first.clone()
            },
            BlockHeader {
                number: 11,
                ..first.clone()
            },
            BlockHeader {
                parent_hash: H256::zero(),
                ..first
            },
        ] {
            assert!(check_first_pos_block(&parent, &wrong).is_err());
        }
    }

    #[test]
    fn only_blocks_between_genesis_and_the_first_pos_block_are_replayed_only() {
        let retention = ChainHistoryRetention::PostMerge {
            first_pos_block: 194,
        };
        assert!(!retention.replays_only(0));
        assert!(retention.replays_only(1));
        assert!(retention.replays_only(193));
        assert!(!retention.replays_only(194));
        assert!(!retention.replays_only(u64::MAX));
        for number in [0, 1, 193, 194] {
            assert!(!ChainHistoryRetention::All.replays_only(number));
        }
        // A chain proof-of-stake from genesis, or from block 1, replays nothing.
        for first_pos_block in [0, 1] {
            let retention = ChainHistoryRetention::PostMerge { first_pos_block };
            assert!((0..4).all(|number| !retention.replays_only(number)));
        }
    }

    #[test]
    fn records_round_trip_and_unknown_ones_are_refused() {
        for record in [
            RecordedChainHistory::PostMergePending,
            RecordedChainHistory::PostMerge { first_pos_block: 0 },
            RecordedChainHistory::PostMerge {
                first_pos_block: 15_537_394,
            },
            RecordedChainHistory::PostMerge {
                first_pos_block: u64::MAX,
            },
            RecordedChainHistory::PostMergeDeclined {
                first_pos_block: 1_450_409,
            },
        ] {
            assert_eq!(
                RecordedChainHistory::decode(&record.encode()).unwrap(),
                record
            );
        }
        for bytes in [
            &[][..],
            &[0x00],
            &[0x04],
            &[POST_MERGE_DECLINED_TAG],
            &[POST_MERGE_TAG, 1, 2],
            &[PENDING_TAG, 0],
        ] {
            assert!(
                RecordedChainHistory::decode(bytes).is_err(),
                "{bytes:02x?} must be refused"
            );
        }
        for record in [
            RecordedChainHistory::PostMergePending,
            RecordedChainHistory::PostMergeDeclined {
                first_pos_block: 194,
            },
        ] {
            assert_eq!(record.retention(), ChainHistoryRetention::All, "{record:?}");
        }
    }

    #[test]
    fn replay_rows_round_trip_and_sort_by_height() {
        let body = vec![0xc3, 0xc0, 0xc0, 0xc0];
        let receipts = vec![1, 0, 0, 0, 0];
        let row = encode_replay_row(&body, Some(&receipts)).unwrap();
        assert_eq!(decode_replay_row(&row).unwrap(), (&body[..], &receipts[..]));
        let row = encode_replay_row(&body, None).unwrap();
        assert_eq!(decode_replay_row(&row).unwrap(), (&body[..], &[][..]));
        for broken in [&row[..3], &row[..row.len() - 1], &[2, 0, 0, 0, 0][..]] {
            assert!(decode_replay_row(broken).is_err());
        }
        // Rows sort by height, whatever their hashes, and the bound above a height sorts
        // after every row at it and before every row above it.
        let low = replay_key(255, H256::repeat_byte(0xff));
        let high = replay_key(256, H256::zero());
        assert!(low < high);
        assert!(low.as_slice() < replay_key_above(255).as_slice());
        assert!(replay_key_above(255).as_slice() <= high.as_slice());
        assert_eq!(replay_key_above(u64::MAX), u64::MAX.to_be_bytes());
        assert_eq!(replay_key_number(&high).unwrap(), 256);
        assert!(replay_key_number(&high[..7]).is_err());
    }

    fn bounds(safe: BlockNumber) -> ReplayPruneBounds {
        ReplayPruneBounds {
            first_pos_block: 194,
            disk_edge: safe,
            head: safe,
            irreversible: safe,
            reorg_floor: safe,
            pruned_through: None,
        }
    }

    #[test]
    fn rows_go_up_to_seven_blocks_below_the_lowest_bound() {
        // Each bound alone holds the deletion back.
        for lowest in 0..4 {
            let mut each = bounds(1_000);
            match lowest {
                0 => each.disk_edge = 100,
                1 => each.head = 100,
                2 => each.irreversible = 100,
                _ => each.reorg_floor = 100,
            }
            assert_eq!(replay_discard_through(&each), Some(93));
        }
        // Nothing below the overlap.
        assert_eq!(replay_discard_through(&bounds(6)), None);
    }

    #[test]
    fn rows_go_many_at_a_time_but_for_the_last_ones() {
        let after = |pruned_through, safe| {
            replay_discard_through(&ReplayPruneBounds {
                pruned_through,
                ..bounds(safe)
            })
        };
        assert_eq!(after(None, 63 + 7), None);
        assert_eq!(after(None, 64 + 7), Some(64));
        assert_eq!(after(Some(64), 64 + 7), None);
        assert_eq!(after(Some(64), 127 + 7), None);
        assert_eq!(after(Some(64), 128 + 7), Some(128));
        assert_eq!(after(Some(128), 192 + 7), Some(192));
        // Block 193 is the last one with a row.
        assert_eq!(after(Some(192), 193 + 7), Some(193));
        assert_eq!(after(Some(150), 192 + 7), None);
        assert_eq!(after(Some(150), 193 + 7), Some(193));
    }

    #[test]
    fn rows_stop_at_the_block_before_the_first_pos_block_and_retire_once() {
        // Six blocks past the first proof-of-stake block, every row goes, once.
        assert_eq!(replay_discard_through(&bounds(194 + 6)), Some(193));
        assert_eq!(replay_discard_through(&bounds(194 + 5)), Some(192));
        assert_eq!(replay_discard_through(&bounds(u64::MAX)), Some(193));
        let retired = ReplayPruneBounds {
            pruned_through: Some(193),
            ..bounds(10_000)
        };
        assert_eq!(replay_discard_through(&retired), None);
        // A chain with no block before its first proof-of-stake block has no rows.
        for first_pos_block in [0, 1] {
            let none = ReplayPruneBounds {
                first_pos_block,
                ..bounds(10_000)
            };
            assert_eq!(replay_discard_through(&none), None);
        }
    }
}
