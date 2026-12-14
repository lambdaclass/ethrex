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
//! A forkchoice update judges where the new canonical chain stands by state roots, not
//! block hashes: a sibling that left the same state root (identical transactions, another
//! `extraData`) stands on the same state. Walking the new canonical chain down from the
//! head (at most from the old tip's height) to just below the pivot, the first block
//! whose state root is the old tip's or the pivot's decides.
//!
//! - A deep reorg's forkchoice update **writes** the marker, replacing any earlier one.
//!   Its overlay is installed held: no commit folds it into disk before that update is
//!   durable, so a crash never finds the disk on a chain that is not canonical with no
//!   marker saying how to get back.
//! - An update whose chain stands on the pivot's state (the new chain goes on, switches
//!   to a fork above the pivot, or to a sibling of the pivot with its state root)
//!   **keeps** it.
//! - One whose chain stands on the old tip's state, the state on disk, **clears** it,
//!   and the overlay and the layers built on it are dropped.
//! - One whose chain stands on neither is refused as unreachable, and the engine API
//!   answers it by syncing, as for any head whose state it cannot reach. Only a deep
//!   reorg moves the chain below the pivot, and it writes its own marker: a second deep
//!   reorg before the reconciliation pivots at or below the first one's, and checks the
//!   journal entries above the first pivot against the old chain, not the canonical one.
//! - The reconciliation commit **deletes** it, whichever block its layer is at.
//! - A marker that no longer matches the disk (its old tip's state is not the disk
//!   state) is **stale**: deleted when a forkchoice update meets it.
//!
//! While the marker exists, finality pruning stops at the pivot. That pins a fixed set of
//! entries, the old chain's above the pivot: nothing else is journaled until the
//! reconciliation, which is the first commit. The pin is never lifted for a live marker:
//! deleting it would leave a node that crashes before the reconciliation unable to start.
//! A marker that outlives finality by [`PIN_SANITY_LIMIT`] blocks means commits have
//! stopped (layers piling up in memory), which every forkchoice update then logs as an
//! error, and `ethrex check-db` reports the marker.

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

/// How far finality may pass a marker's pivot before every forkchoice update logs it as
/// an error. The reconciliation normally runs `DB_COMMIT_THRESHOLD` blocks after the
/// pivot at most, while finality trails the head, so a live marker never gets near this
/// (see the module docs).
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

pub(crate) fn canonical_hash(
    view: &dyn StorageReadView,
    number: BlockNumber,
) -> Result<Option<H256>, StoreError> {
    Ok(view
        .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes))
        .transpose()?)
}

/// Which state the canonical chain stands on, judged by state roots: walking the canonical
/// chain down from `top` (at most the old tip's height) to just below the pivot, the
/// first block whose state root is the old tip's (the state on disk) or the pivot's (the
/// state the overlay rebuilds). Roots, not hashes: a sibling of either block that left
/// the same state root (identical transactions, another `extraData`) stands on the
/// same state. `None` when neither appears in that range.
fn canonical_stands_on(
    view: &dyn StorageReadView,
    marker: &DeepReorgMarker,
    top: BlockNumber,
    hash_at: impl Fn(BlockNumber) -> Result<Option<H256>, StoreError>,
) -> Result<Option<MarkerFate>, StoreError> {
    let (Some(tip), Some(pivot)) = (
        header(view, marker.old_tip_hash)?,
        header(view, marker.pivot_hash)?,
    ) else {
        return Ok(None);
    };
    let floor = marker.pivot_number.saturating_sub(1);
    let mut number = top.min(marker.old_tip_number);
    while number >= floor {
        if let Some(hash) = hash_at(number)?
            && let Some(block) = header(view, hash)?
        {
            if block.state_root == tip.state_root {
                return Ok(Some(MarkerFate::Clear));
            }
            if block.state_root == pivot.state_root {
                return Ok(Some(MarkerFate::Keep));
            }
        }
        if number == 0 {
            break;
        }
        number -= 1;
    }
    Ok(None)
}

/// Decides what a forkchoice update to `head_number` / `head_hash`, writing
/// `new_canonical_blocks`, does with `marker` (see the module docs): clear it when the
/// new canonical chain stands on the state on disk, keep it when it stands on the
/// pivot's, and strand it otherwise.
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
    Ok(canonical_stands_on(view, marker, head_number, hash_after)?.unwrap_or(MarkerFate::Strand))
}

/// The state root the overlay rebuilt from the journal resolves to: the hash of its
/// account-trie root node, or the disk's where the journal never touched it.
pub fn reconstructed_root(
    view: &dyn StorageReadView,
    overlay: &crate::layering::Overlay,
) -> Result<H256, StoreError> {
    let cf = crate::layering::OverlayCf::classify_by_key_length(0);
    match overlay.lookup(cf, &[]) {
        Some(row) => root_of_row(row.as_deref()),
        None => root_of_row(view.get(ACCOUNT_TRIE_NODES, &[])?.as_deref()),
    }
}

pub(crate) fn header(
    view: &dyn StorageReadView,
    hash: H256,
) -> Result<Option<BlockHeader>, StoreError> {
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
    let latest = view
        .get(
            crate::api::tables::CHAIN_DATA,
            &crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber),
        )?
        .map(crate::store::decode_block_number)
        .transpose()?
        .unwrap_or(old_tip_number);
    match canonical_stands_on(view, marker, latest, |n| canonical_hash(view, n))? {
        Some(MarkerFate::Keep) => {}
        Some(_) => {
            return Ok(Err(format!(
                "the canonical chain is back on old tip {old_tip_number}'s state"
            )));
        }
        None => {
            return Ok(Err(format!(
                "no canonical block from {} up has pivot {pivot_number}'s state root",
                pivot_number.saturating_sub(1)
            )));
        }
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
    // The entries chain by their recorded roots; check that their diffs rebuild the
    // pivot's state too, at least at the account-trie root.
    let overlay = match crate::layering::Overlay::from_journal_view(
        view,
        old_tip_number,
        pivot_number + 1,
        |n| hashes.get(&n).copied(),
    ) {
        Ok(overlay) => overlay,
        Err(err) => return Ok(Err(format!("the journal does not unwind: {err}"))),
    };
    let rebuilt = reconstructed_root(view, &overlay)?;
    let Some(pivot) = header(view, pivot_hash)? else {
        return Ok(Err(format!("pivot {pivot_number} has no stored header")));
    };
    if rebuilt != pivot.state_root {
        return Ok(Err(format!(
            "the journal rebuilds state root {rebuilt:#x}, not pivot {pivot_number}'s ({:#x})",
            pivot.state_root
        )));
    }
    Ok(Ok(hashes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::StorageBackend, backend::in_memory::InMemoryBackend, journal::JournalEntry};
    use ethrex_crypto::NativeCrypto;
    use ethrex_trie::{Nibbles, Node, node::LeafNode};

    /// A state root and its root node, a leaf that `tag` picks.
    fn state(tag: u8) -> (H256, Vec<u8>) {
        let node = Node::from(LeafNode {
            partial: Nibbles::from_bytes(&[tag; 32]),
            value: vec![tag; 8],
        });
        (
            node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
            node.encode_to_vec(),
        )
    }

    /// An old chain 1 (pivot) - 2 - 3 (old tip, whose state is on disk), with the pivot
    /// canonical and journal entries for 2 and 3 that unwind the disk to the pivot's state.
    struct Fixture {
        backend: InMemoryBackend,
        marker: DeepReorgMarker,
        hashes: Vec<H256>,
        /// The root nodes of the states after blocks 1, 2 and 3.
        nodes: Vec<Vec<u8>>,
    }

    fn header_hash(header: &BlockHeader) -> (H256, Vec<u8>) {
        let raw = header.encode_to_vec();
        (H256(keccak_hash(&raw)), raw)
    }

    fn fixture() -> Fixture {
        let backend = InMemoryBackend::open().unwrap();
        let states = [state(1), state(2), state(3)];
        let roots: Vec<H256> = states.iter().map(|(root, _)| *root).collect();
        let nodes: Vec<Vec<u8>> = states.iter().map(|(_, node)| node.clone()).collect();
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
            let (hash, raw) = header_hash(&header);
            tx.put(HEADERS, &hash.encode_to_vec(), &raw).unwrap();
            if i > 0 {
                let entry = JournalEntry {
                    block_hash: hash,
                    parent_state_root: roots[i - 1],
                    account_trie_diff: vec![(vec![], Some(nodes[i - 1].clone()))],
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
        tx.put(ACCOUNT_TRIE_NODES, &[], &nodes[2]).unwrap();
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
            nodes,
        }
    }

    fn put_entry(f: &Fixture, number: BlockNumber, entry: JournalEntry) {
        let mut tx = f.backend.begin_write().unwrap();
        tx.put(STATE_HISTORY, &number.to_be_bytes(), &entry.encode())
            .unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn verify_checks_hashes_and_parent_roots() {
        let f = fixture();
        let view = f.backend.begin_read().unwrap();
        let hashes = verify(view.as_ref(), &f.marker).unwrap().unwrap();
        assert_eq!(hashes.get(&2), Some(&f.hashes[1]));
        assert_eq!(hashes.get(&3), Some(&f.hashes[2]));
        drop(view);

        // An entry whose diffs do not rebuild the pivot's state: its recorded roots chain,
        // but the account-trie root it restores is block 2's.
        let pivot_entry = |node: &Vec<u8>| JournalEntry {
            block_hash: f.hashes[1],
            parent_state_root: state(1).0,
            account_trie_diff: vec![(vec![], Some(node.clone()))],
            storage_trie_diff: vec![],
            account_flat_diff: vec![],
            storage_flat_diff: vec![],
        };
        put_entry(&f, 2, pivot_entry(&f.nodes[1]));
        let view = f.backend.begin_read().unwrap();
        let why = verify(view.as_ref(), &f.marker).unwrap().unwrap_err();
        assert!(why.contains("rebuilds state root"), "{why}");
        drop(view);
        put_entry(&f, 2, pivot_entry(&f.nodes[0]));

        // An entry that names the right block but records another parent root does not
        // unwind the disk to the pivot's state.
        put_entry(
            &f,
            3,
            JournalEntry {
                block_hash: f.hashes[2],
                parent_state_root: H256::repeat_byte(0xee),
                account_trie_diff: vec![(vec![], Some(f.nodes[1].clone()))],
                storage_trie_diff: vec![],
                account_flat_diff: vec![],
                storage_flat_diff: vec![],
            },
        );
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
        // Below the pivot, with neither state canonical.
        assert_eq!(fate(&[(1, other)], 2, other), MarkerFate::Strand);
        drop(view);

        // A sibling of the pivot that left the same state root (another `extraData`)
        // stands on the pivot's state, and a sibling of the old tip on the disk's.
        let mut tx = f.backend.begin_write().unwrap();
        let mut siblings = Vec::new();
        for i in [0usize, 2] {
            let view = f.backend.begin_read().unwrap();
            let mut sibling = header(view.as_ref(), f.hashes[i]).unwrap().unwrap();
            sibling.extra_data = vec![0x5b].into();
            sibling.hash = Default::default();
            let (hash, raw) = header_hash(&sibling);
            tx.put(HEADERS, &hash.encode_to_vec(), &raw).unwrap();
            siblings.push(hash);
        }
        tx.commit().unwrap();
        let view = f.backend.begin_read().unwrap();
        let fate = |blocks: &[(BlockNumber, H256)], head: BlockNumber, hash: H256| {
            fate_after_forkchoice(view.as_ref(), &f.marker, blocks, head, hash).unwrap()
        };
        assert_eq!(fate(&[], 1, siblings[0]), MarkerFate::Keep);
        assert_eq!(fate(&[(2, f.hashes[1])], 3, siblings[1]), MarkerFate::Clear);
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
