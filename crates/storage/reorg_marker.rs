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
//!
//! ## Lifecycle
//!
//! - A deep reorg's forkchoice update **writes** the marker, replacing any earlier one.
//!   Its overlay is installed held: no commit folds it into disk before that update is
//!   durable, so a crash never finds the disk on a chain that is not canonical with no
//!   marker saying how to get back.
//! - A later forkchoice update that keeps the pivot canonical and does not return to the
//!   old tip (the new chain goes on, or switches to a fork above the pivot whose state
//!   the cached layers hold) **keeps** it.
//! - One that makes the old tip canonical again **clears** it, and the overlay and the
//!   layers built on it are dropped: the state on disk is canonical again.
//! - One that makes neither canonical is **refused**: only a deep reorg can move below
//!   the pivot, and it writes its own marker. A second deep reorg before the
//!   reconciliation pivots at or below the first one's, and checks the journal entries
//!   above the first pivot against the old chain, not the canonical one.
//! - The reconciliation commit **deletes** it, whichever block its layer is at.
//! - A marker that no longer matches the disk (its old tip's state is not the disk
//!   state) is **stale**: deleted when a forkchoice update meets it, instead of pinning
//!   the journal for good.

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

/// How far finality may pass a marker's pivot before a forkchoice update checks the
/// marker against the disk. The reconciliation normally runs `DB_COMMIT_THRESHOLD`
/// blocks after the pivot at most, while finality trails the head, so a live marker
/// never gets near this.
pub const PIN_SANITY_LIMIT: BlockNumber = 512;

/// What a forkchoice update does with the deep-reorg marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerFate {
    /// The update is a deep reorg and writes its own marker.
    Written,
    /// There is no marker, or the update keeps it: the pivot stays canonical.
    Keep,
    /// The update makes the old tip canonical again: the marker is deleted.
    Clear,
    /// The marker no longer matches the disk: it is deleted.
    Stale,
    /// The update would leave neither the pivot nor the old tip canonical: refused.
    Strand,
}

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

/// Whether `marker` still describes the disk: the state on disk is its old tip's.
pub fn is_live(view: &dyn StorageReadView, marker: &DeepReorgMarker) -> Result<bool, StoreError> {
    let Some(tip) = header(view, marker.old_tip_hash)? else {
        return Ok(false);
    };
    Ok(tip.state_root == root_of_row(view.get(ACCOUNT_TRIE_NODES, &[])?.as_deref())?)
}

fn canonical_hash(
    view: &dyn StorageReadView,
    number: BlockNumber,
) -> Result<Option<H256>, StoreError> {
    Ok(view
        .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes))
        .transpose()?)
}

/// Decides what a forkchoice update to `head_number` / `head_hash`, writing
/// `new_canonical_blocks`, does with `marker` (see the module docs).
pub fn fate_after_forkchoice(
    view: &dyn StorageReadView,
    marker: &DeepReorgMarker,
    new_canonical_blocks: &[(BlockNumber, H256)],
    head_number: BlockNumber,
    head_hash: H256,
) -> Result<MarkerFate, StoreError> {
    let hash_after = |number: BlockNumber| -> Result<Option<H256>, StoreError> {
        if number > head_number {
            return Ok(None);
        }
        if number == head_number {
            return Ok(Some(head_hash));
        }
        match new_canonical_blocks.iter().find(|(n, _)| *n == number) {
            Some((_, hash)) => Ok(Some(*hash)),
            None => canonical_hash(view, number),
        }
    };
    if !is_live(view, marker)? {
        return Ok(MarkerFate::Stale);
    }
    if hash_after(marker.old_tip_number)? == Some(marker.old_tip_hash) {
        return Ok(MarkerFate::Clear);
    }
    if hash_after(marker.pivot_number)? == Some(marker.pivot_hash) {
        return Ok(MarkerFate::Keep);
    }
    Ok(MarkerFate::Strand)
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
    // The state root of each old-chain block's parent, which its journal entry must
    // record: the entries chain the disk state back to the pivot's.
    let mut parent_roots = HashMap::new();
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
        parent_roots.insert(current.number, parent.state_root);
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
        let Ok(entry) = JournalEntry::decode(&bytes) else {
            return Ok(Err(format!(
                "the journal entry for block {number} does not decode"
            )));
        };
        if Some(&entry.block_hash) != hashes.get(&number) {
            return Ok(Err(format!(
                "the journal entry for block {number} is not the old chain's"
            )));
        }
        if Some(&entry.parent_state_root) != parent_roots.get(&number) {
            return Ok(Err(format!(
                "the journal entry for block {number} records parent state root {:#x}, not \
                 its parent block's",
                entry.parent_state_root
            )));
        }
    }
    Ok(Ok(hashes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::StorageBackend, backend::in_memory::InMemoryBackend, journal::JournalEntry};
    use ethrex_trie::EMPTY_TRIE_HASH;

    /// An old chain 1 (pivot) - 2 - 3 (old tip, whose state is the empty disk state), with
    /// the pivot canonical and journal entries for 2 and 3.
    struct Fixture {
        backend: InMemoryBackend,
        marker: DeepReorgMarker,
        hashes: Vec<H256>,
    }

    fn fixture() -> Fixture {
        let backend = InMemoryBackend::open().unwrap();
        let roots = [
            H256::repeat_byte(0xa1),
            H256::repeat_byte(0xa2),
            EMPTY_TRIE_HASH,
        ];
        let mut parent = H256::repeat_byte(0x99);
        let mut hashes = Vec::new();
        let mut tx = backend.begin_write().unwrap();
        for (i, root) in roots.iter().enumerate() {
            let header = BlockHeader {
                number: i as u64 + 1,
                parent_hash: parent,
                state_root: *root,
                ..Default::default()
            };
            let raw = header.encode_to_vec();
            let hash = H256(keccak_hash(&raw));
            tx.put(HEADERS, &hash.encode_to_vec(), &raw).unwrap();
            if i > 0 {
                let entry = JournalEntry {
                    block_hash: hash,
                    parent_state_root: roots[i - 1],
                    account_trie_diff: vec![],
                    storage_trie_diff: vec![],
                    account_flat_diff: vec![],
                    storage_flat_diff: vec![],
                };
                tx.put(
                    STATE_HISTORY,
                    &(i as u64 + 1).to_be_bytes(),
                    &entry.encode(),
                )
                .unwrap();
            }
            hashes.push(hash);
            parent = hash;
        }
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &1u64.to_le_bytes(),
            &hashes[0].encode_to_vec(),
        )
        .unwrap();
        tx.commit().unwrap();
        let marker = DeepReorgMarker {
            old_tip_number: 3,
            old_tip_hash: hashes[2],
            pivot_number: 1,
            pivot_hash: hashes[0],
        };
        Fixture {
            backend,
            marker,
            hashes,
        }
    }

    #[test]
    fn verify_checks_hashes_and_parent_roots() {
        let f = fixture();
        let view = f.backend.begin_read().unwrap();
        let hashes = verify(view.as_ref(), &f.marker).unwrap().unwrap();
        assert_eq!(hashes.get(&2), Some(&f.hashes[1]));
        assert_eq!(hashes.get(&3), Some(&f.hashes[2]));
        drop(view);

        // An entry that names the right block but records another parent root does not
        // unwind the disk to the pivot's state.
        let mut tx = f.backend.begin_write().unwrap();
        let entry = JournalEntry {
            block_hash: f.hashes[2],
            parent_state_root: H256::repeat_byte(0xee),
            account_trie_diff: vec![],
            storage_trie_diff: vec![],
            account_flat_diff: vec![],
            storage_flat_diff: vec![],
        };
        tx.put(STATE_HISTORY, &3u64.to_be_bytes(), &entry.encode())
            .unwrap();
        tx.commit().unwrap();
        let view = f.backend.begin_read().unwrap();
        let why = verify(view.as_ref(), &f.marker).unwrap().unwrap_err();
        assert!(why.contains("parent state root"), "{why}");
    }

    #[test]
    fn forkchoice_keeps_clears_or_refuses_the_marker() {
        let f = fixture();
        let view = f.backend.begin_read().unwrap();
        let fate = |blocks: &[(BlockNumber, H256)], head: BlockNumber, hash: H256| {
            fate_after_forkchoice(view.as_ref(), &f.marker, blocks, head, hash).unwrap()
        };
        let other = H256::repeat_byte(0x77);
        // The new chain goes on above the pivot.
        assert_eq!(fate(&[(2, other)], 3, other), MarkerFate::Keep);
        // Back to the old tip, or past it on the old chain.
        assert_eq!(fate(&[(2, f.hashes[1])], 3, f.hashes[2]), MarkerFate::Clear);
        assert_eq!(
            fate(&[(2, f.hashes[1]), (3, f.hashes[2])], 4, other),
            MarkerFate::Clear
        );
        // Below the pivot, with neither canonical.
        assert_eq!(fate(&[(1, other)], 2, other), MarkerFate::Strand);
        drop(view);

        // A marker whose old tip is not the disk state any more is stale.
        let stale = DeepReorgMarker {
            old_tip_hash: H256::repeat_byte(0x55),
            ..f.marker
        };
        let view = f.backend.begin_read().unwrap();
        assert_eq!(
            fate_after_forkchoice(view.as_ref(), &stale, &[], 3, other).unwrap(),
            MarkerFate::Stale
        );
        assert!(!is_live(view.as_ref(), &stale).unwrap());
        assert!(is_live(view.as_ref(), &f.marker).unwrap());
    }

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
