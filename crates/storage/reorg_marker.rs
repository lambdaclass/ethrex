//! # Interrupted deep reorgs
//!
//! A deep reorg (one whose pivot is below the state on disk) does not move the state
//! on disk when it becomes canonical. `reorg_apply_deep` rebuilds the pivot's state in
//! memory as an overlay over the old chain's disk state, from the state-history
//! journal, re-executes the new chain on top, and makes it canonical with a forkchoice
//! update. The disk state moves only later, when the first new-chain layer commits:
//! that commit (the reconciliation, see `commit_to_disk`) folds the overlay in and
//! deletes the old chain's journal entries, in one write. That is
//! `DB_COMMIT_THRESHOLD` blocks after the pivot, so for that long the canonical chain
//! does not contain the block whose state is on disk, and a node that stops in that
//! window cannot find any canonical block whose state it holds.
//!
//! The forkchoice update that makes the new chain canonical therefore also writes a
//! [`DeepReorgMarker`], naming the old chain's block whose state is on disk and the
//! pivot. While it exists, finality pruning keeps the journal entries above the
//! pivot. On start, [`verify`] checks the marker against the disk, and the node
//! rebuilds the same overlay, so the state at the pivot is readable again and the
//! canonical blocks above it are re-executed as after any restart. The
//! reconciliation commit deletes the marker in the same write that moves the disk to
//! the new chain, so a crash on either side of it leaves a database startup recovers.
//!
//! Rejected alternatives: reconciling eagerly at the forkchoice update puts a trie
//! write the size of the reorg on the forkchoice path; recovering from the journal
//! alone, with no marker, depends on entries finality pruning can delete; delaying
//! the forkchoice update until the reconciliation leaves the opposite window, a disk
//! state on a chain that is not canonical yet.

use std::collections::HashMap;

use ethrex_common::{
    H256,
    types::{BlockHeader, BlockNumber},
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

use crate::{
    api::{
        StorageReadView,
        tables::{ACCOUNT_TRIE_NODES, CANONICAL_BLOCK_HASHES, HEADERS, MISC_VALUES, STATE_HISTORY},
    },
    error::StoreError,
    journal::JournalEntry,
    store::root_of_row,
};

// Demo for #7757 (soundness-sync): a production change to covered code. Do not merge.
#[allow(dead_code)]
const SOUNDNESS_SYNC_DEMO: u8 = 0;

/// Key of the marker in `MISC_VALUES`.
pub const DEEP_REORG_MARKER_KEY: &[u8] = b"deep_reorg_marker";

/// A deep reorg that is canonical while the state on disk is still the old chain's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeepReorgMarker {
    /// The old chain's block whose state is on disk: the newest journal entry when the
    /// reorg was applied.
    pub old_tip_number: BlockNumber,
    pub old_tip_hash: H256,
    /// The highest block both chains share. The journal entries
    /// `pivot_number + 1..=old_tip_number` unwind the disk state to its state.
    pub pivot_number: BlockNumber,
    pub pivot_hash: H256,
}

const ENCODED_LEN: usize = 80;

impl DeepReorgMarker {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENCODED_LEN);
        out.extend_from_slice(&self.old_tip_number.to_be_bytes());
        out.extend_from_slice(self.old_tip_hash.as_bytes());
        out.extend_from_slice(&self.pivot_number.to_be_bytes());
        out.extend_from_slice(self.pivot_hash.as_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != ENCODED_LEN {
            return Err(StoreError::Custom(format!(
                "deep-reorg marker has {} bytes, expected {ENCODED_LEN}",
                bytes.len()
            )));
        }
        let number = |at: usize| {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&bytes[at..at + 8]);
            BlockNumber::from_be_bytes(buf)
        };
        Ok(Self {
            old_tip_number: number(0),
            old_tip_hash: H256::from_slice(&bytes[8..40]),
            pivot_number: number(40),
            pivot_hash: H256::from_slice(&bytes[48..80]),
        })
    }

    /// Reads the marker, if there is one.
    pub fn read(view: &dyn StorageReadView) -> Result<Option<Self>, StoreError> {
        view.get(MISC_VALUES, DEEP_REORG_MARKER_KEY)?
            .map(|bytes| Self::decode(&bytes))
            .transpose()
    }
}

fn header(view: &dyn StorageReadView, hash: H256) -> Result<Option<BlockHeader>, StoreError> {
    let Some(raw) = view.get(HEADERS, &hash.encode_to_vec())? else {
        return Ok(None);
    };
    if H256(keccak_hash(&raw)) != hash {
        return Ok(None);
    }
    Ok(BlockHeader::decode(&raw).ok())
}

/// Checks `marker` against the disk, the way startup relies on it:
///
/// - the state on disk is the old tip's;
/// - the old tip's headers chain down to the pivot;
/// - the pivot is canonical, so the canonical blocks above it can be re-executed on
///   its state;
/// - the journal holds an entry for every old-chain block above the pivot.
///
/// Returns the old chain's hashes above the pivot, by number, which the overlay is
/// rebuilt against, or why the marker cannot be used.
pub fn verify(
    view: &dyn StorageReadView,
    marker: &DeepReorgMarker,
) -> Result<Result<HashMap<BlockNumber, H256>, String>, StoreError> {
    let DeepReorgMarker {
        old_tip_number,
        old_tip_hash,
        pivot_number,
        pivot_hash,
    } = *marker;
    if old_tip_number <= pivot_number {
        return Ok(Err(format!(
            "old tip {old_tip_number} is not above the pivot {pivot_number}"
        )));
    }
    let Some(tip) = header(view, old_tip_hash)? else {
        return Ok(Err(format!(
            "old tip {old_tip_number} {old_tip_hash:#x} has no stored header"
        )));
    };
    let disk_root = root_of_row(view.get(ACCOUNT_TRIE_NODES, &[])?.as_deref())?;
    if tip.state_root != disk_root {
        return Ok(Err(format!(
            "the state on disk ({disk_root:#x}) is not old tip {old_tip_number}'s ({:#x})",
            tip.state_root
        )));
    }
    let mut hashes = HashMap::new();
    let mut current = tip;
    let mut hash = old_tip_hash;
    while current.number > pivot_number {
        hashes.insert(current.number, hash);
        hash = current.parent_hash;
        let Some(parent) = header(view, hash)? else {
            return Ok(Err(format!(
                "old-chain block {} {hash:#x} has no stored header",
                current.number - 1
            )));
        };
        current = parent;
    }
    if current.number != pivot_number || hash != pivot_hash {
        return Ok(Err(format!(
            "the old chain does not descend from pivot {pivot_number} {pivot_hash:#x}"
        )));
    }
    let canonical = view
        .get(CANONICAL_BLOCK_HASHES, &pivot_number.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes))
        .transpose()?;
    if canonical != Some(pivot_hash) {
        return Ok(Err(format!("pivot {pivot_number} is no longer canonical")));
    }
    for number in pivot_number + 1..=old_tip_number {
        let Some(bytes) = view.get(STATE_HISTORY, &number.to_be_bytes())? else {
            return Ok(Err(format!("the journal has no entry for block {number}")));
        };
        match JournalEntry::decode_block_hash(&bytes) {
            Ok(named) if Some(&named) == hashes.get(&number) => {}
            _ => {
                return Ok(Err(format!(
                    "the journal entry for block {number} is not the old chain's"
                )));
            }
        }
    }
    Ok(Ok(hashes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trips() {
        let marker = DeepReorgMarker {
            old_tip_number: 140,
            old_tip_hash: H256::repeat_byte(1),
            pivot_number: 5,
            pivot_hash: H256::repeat_byte(2),
        };
        assert_eq!(DeepReorgMarker::decode(&marker.encode()).unwrap(), marker);
        assert!(DeepReorgMarker::decode(&[0; 79]).is_err());
    }
}
