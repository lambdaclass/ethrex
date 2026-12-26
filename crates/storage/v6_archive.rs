//! Crash-safe coordination between EthrexDB v6 (`is_inline_merkle_v2`) and an attached
//! [`ArchiveBackend`].
//!
//! ## Three-database durability contract
//!
//! On EthrexDB v6, live state lives in EthrexDB's COW B-tree (whose durable frontier only
//! advances when a checkpoint seals its superblock), canonical chain metadata & bodies/receipts
//! live in main RocksDB, and historical flat reverse diffs live in Archive RocksDB.
//!
//! During execution of speculative blocks above EthrexDB's durable head, per-block reverse flat
//! diffs ([`ArchiveCommitLayer`]) are staged privately in [`SpeculativeV6ArchiveBuffer`], keyed by
//! `BlockHash`. Only the blocks EthrexDB holds have one there: its head and its ancestors down to
//! the durable head. A block validated without being committed, or rolled back since, can only be
//! sealed after EthrexDB commits it again, and that takes executing it again, which captures its
//! diff anew. Nothing enters Archive RocksDB until a checkpoint has reserved a canonical target
//! `T = (tnum, thash)` above the durable head `D`. Every checkpoint of the backend, whichever
//! thread runs it, then goes through [`V6ArchiveCheckpoints`]:
//!
//! 1. The backend syncs CodeSlab and the main RocksDB WAL.
//! 2. [`CheckpointArchiveHook::before_superblock_seal`] collects the contiguous canonical
//!    [`ArchiveCommitLayer`]s of `D + 1 ..= tnum`, failing closed if any is missing, and commits
//!    them durably to Archive RocksDB. If this fails, nothing is sealed.
//! 3. The backend seals EthrexDB's superblock at `T`.
//! 4. [`CheckpointArchiveHook::after_superblock_seal`] evicts the layers `<= tnum`, or, when the
//!    seal failed, refuses every later checkpoint until a restart.
//!
//! On startup, [`reconcile_v6_archive_on_startup`] calls
//! `archive.reconcile_to(durable_head_number, Some(durable_head_hash))`:
//! - Crash before step 3: Archive drops unpublished entries above `durable_head_number`.
//! - Crash after step 3: Archive already matches `durable_head_number` and `durable_head_hash`.
//! - Archive behind `durable_head_number`: fails closed with a clear error.
//!
//! ## Lock order
//!
//! `fcu_lock` -> checkpoint pause -> `gate` -> `ckpt_lock` -> `v2_branch_lock` (released once the
//! target is reserved) -> `pub_fence` -> `layers`. The hook runs under `ckpt_lock` and
//! `pub_fence`, takes `layers` only to copy or evict entries, never across I/O, and takes neither
//! `v2_branch_lock` nor `pub_fence`. Block import takes `layers` alone, and archived reads take
//! none of these locks, so neither ever waits for a checkpoint.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use ethrex_common::{
    Address, H256,
    constants::EMPTY_TRIE_HASH,
    types::{AccountState, AccountUpdate, BlockHash, BlockHeader, BlockNumber},
    utils::keccak,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::warn;

use crate::{
    Store,
    api::{
        ArchiveSealToken, CheckpointArchiveHook, CheckpointSeal, StorageReadView,
        tables::{ACCOUNT_FLATKEYVALUE, CANONICAL_BLOCK_HASHES, HEADERS, STORAGE_FLATKEYVALUE},
    },
    archive::{
        ArchiveBackend, ArchiveCommitLayer, ArchiveCommitLayerRef, NativeMerkleBlockRootInput,
        NativeMerkleCommitBatch,
    },
    error::StoreError,
    journal::ReverseDiffEntry,
    layering::{account_leaf_key, storage_trie_prefix},
};

/// `MISC_VALUES` key persisting non-zero genesis storage slot hashes for wipe-safe EthrexDB v6
/// archive capture across bare reopens (e.g. `load_initial_state` or `--skip-genesis-validation`).
pub(crate) const V6_GENESIS_STORAGE_SLOTS_KEY: &[u8] = b"v6_genesis_storage_slots_v1";

/// Encodes `genesis_storage_slots` deterministically for `MISC_VALUES` persistence:
/// `account_count: u32 (BE)` followed by sorted `(acct_hash: [u8; 32], slot_count: u32 (BE), slot_hashes...)`.
pub(crate) fn encode_genesis_storage_slots(slots: &FxHashMap<H256, Vec<H256>>) -> Vec<u8> {
    let mut entries: Vec<(&H256, &Vec<H256>)> = slots.iter().collect();
    entries.sort_unstable_by_key(|(acct, _)| *acct);
    let total_slots: usize = entries.iter().map(|(_, s)| s.len()).sum();
    let mut out = Vec::with_capacity(4 + entries.len() * 36 + total_slots * 32);
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (acct, slot_hashes) in entries {
        out.extend_from_slice(acct.as_bytes());
        out.extend_from_slice(&(slot_hashes.len() as u32).to_be_bytes());
        for slot in slot_hashes {
            out.extend_from_slice(slot.as_bytes());
        }
    }
    out
}

/// Decodes a `V6_GENESIS_STORAGE_SLOTS_KEY` blob back into `genesis_storage_slots`.
pub(crate) fn decode_genesis_storage_slots(
    bytes: &[u8],
) -> Result<FxHashMap<H256, Vec<H256>>, StoreError> {
    if bytes.len() < 4 {
        return Err(StoreError::Custom(
            "corrupted v6 genesis storage slots record: truncated header".to_string(),
        ));
    }
    let acct_count = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let mut cursor = 4usize;
    let mut map: FxHashMap<H256, Vec<H256>> = FxHashMap::default();
    for _ in 0..acct_count {
        if cursor + 36 > bytes.len() {
            return Err(StoreError::Custom(
                "corrupted v6 genesis storage slots record: truncated account entry".to_string(),
            ));
        }
        let acct = H256::from_slice(&bytes[cursor..cursor + 32]);
        cursor += 32;
        let slot_count = u32::from_be_bytes([
            bytes[cursor],
            bytes[cursor + 1],
            bytes[cursor + 2],
            bytes[cursor + 3],
        ]) as usize;
        cursor += 4;
        let needed = slot_count.saturating_mul(32);
        if cursor + needed > bytes.len() {
            return Err(StoreError::Custom(
                "corrupted v6 genesis storage slots record: truncated slot list".to_string(),
            ));
        }
        let mut slot_hashes = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            slot_hashes.push(H256::from_slice(&bytes[cursor..cursor + 32]));
            cursor += 32;
        }
        map.insert(acct, slot_hashes);
    }
    Ok(map)
}

/// Maximum number of speculative per-block archive layers retained in memory.
/// Generously above EthrexDB's 511-block rollback window to accommodate side forks during sync.
pub(crate) const MAX_SPECULATIVE_V6_ARCHIVE_LAYERS: usize = 4096;

/// Environment variable that sets how many bytes of reverse diffs may wait for a checkpoint,
/// instead of [`default_archive_buffer_bytes`].
pub const ARCHIVE_BUFFER_BYTES_ENV: &str = "ETHREX_ARCHIVE_BUFFER_BYTES";

/// Bytes of reverse diffs that may wait for a checkpoint: 512 MiB, or 1 GiB in a bulk ingest on a
/// host with at least 48 GiB of memory, where checkpoints seal more blocks at once.
pub fn default_archive_buffer_bytes(memory_limit: Option<usize>, bulk_ingest: bool) -> usize {
    const MIB: usize = 1024 * 1024;
    const LARGE_HOST_BYTES: usize = 48 * 1024 * MIB;
    if bulk_ingest && memory_limit.is_some_and(|limit| limit >= LARGE_HOST_BYTES) {
        1024 * MIB
    } else {
        512 * MIB
    }
}

/// [`ARCHIVE_BUFFER_BYTES_ENV`], or [`default_archive_buffer_bytes`] of this host.
pub(crate) fn archive_buffer_bytes(bulk_ingest: bool) -> usize {
    std::env::var(ARCHIVE_BUFFER_BYTES_ENV)
        .ok()
        .and_then(|raw| {
            let parsed = raw.trim().parse();
            if parsed.is_err() {
                warn!(
                    value = raw,
                    "Ignoring invalid {ARCHIVE_BUFFER_BYTES_ENV} (expected a number of bytes)"
                );
            }
            parsed.ok()
        })
        .unwrap_or_else(|| {
            default_archive_buffer_bytes(crate::store::detected_memory_limit_bytes(), bulk_ingest)
        })
}

/// Roughly the memory `layer` takes: its keys and values, and what holds each of them.
fn layer_bytes(layer: &ArchiveCommitLayer) -> usize {
    /// What the allocator rounds the key and the value of an entry up by, together.
    const ROUNDING: usize = 32;
    let entries = [
        &layer.account_trie_diff,
        &layer.storage_trie_diff,
        &layer.account_flat_diff,
        &layer.storage_flat_diff,
    ];
    entries
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            size_of::<ReverseDiffEntry>()
                + ROUNDING
                + key.capacity()
                + value.as_ref().map_or(0, Vec::capacity)
        })
        .fold(size_of::<ArchiveCommitLayer>(), usize::saturating_add)
}

/// Speculative per-block [`ArchiveCommitLayer`]s awaiting canonical EthrexDB v6 checkpointing.
///
/// Every checkpoint needs the layer of each block it seals, so none of a block EthrexDB holds is
/// dropped to save memory. Past the byte budget those of other blocks go, and then no further
/// block is taken until a checkpoint has sealed some (see
/// [`Store::build_v6_archive_block_with_view`]).
#[derive(Debug)]
pub(crate) struct SpeculativeV6ArchiveBuffer {
    by_hash: FxHashMap<BlockHash, Arc<ArchiveCommitLayer>>,
    by_number: BTreeMap<BlockNumber, Vec<BlockHash>>,
    /// Sum of [`layer_bytes`] over `by_hash`.
    bytes: usize,
    max_bytes: usize,
}

impl Default for SpeculativeV6ArchiveBuffer {
    fn default() -> Self {
        Self::new(default_archive_buffer_bytes(None, false))
    }
}

impl SpeculativeV6ArchiveBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            by_hash: FxHashMap::default(),
            by_number: BTreeMap::new(),
            bytes: 0,
            max_bytes,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.by_hash.len()
    }

    /// Fails with [`StoreError::ArchiveBufferFull`] when the layers held take the whole budget,
    /// so that they exceed it by one layer at most.
    pub(crate) fn check_has_room(&self) -> Result<(), StoreError> {
        if self.bytes >= self.max_bytes && !self.by_hash.is_empty() {
            return Err(StoreError::ArchiveBufferFull {
                used: self.bytes,
                budget: self.max_bytes,
            });
        }
        Ok(())
    }

    /// Whether the layers held take so much of the budget that a checkpoint should seal some of
    /// their blocks now, before one more is refused.
    pub(crate) fn is_nearly_full(&self) -> bool {
        self.bytes >= self.max_bytes / 4 * 3 && !self.by_hash.is_empty()
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn usage(&self) -> (usize, usize) {
        (self.by_hash.len(), self.bytes)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// Removes the speculative archive layer for `block_hash`, if present.
    pub(crate) fn remove(&mut self, block_hash: &BlockHash) -> bool {
        let Some(removed) = self.by_hash.remove(block_hash) else {
            return false;
        };
        self.bytes = self.bytes.saturating_sub(layer_bytes(&removed));
        if let Some(hashes) = self.by_number.get_mut(&removed.block_number) {
            hashes.retain(|h| h != block_hash);
            if hashes.is_empty() {
                self.by_number.remove(&removed.block_number);
            }
        }
        true
    }

    /// The layers held now, for [`Self::remove_layer`].
    pub(crate) fn layers(&self) -> Vec<Arc<ArchiveCommitLayer>> {
        self.by_hash.values().cloned().collect()
    }

    /// Removes `layer`, unless its block has another one by now.
    pub(crate) fn remove_layer(&mut self, layer: &Arc<ArchiveCommitLayer>) -> bool {
        self.get(&layer.block_hash)
            .is_some_and(|held| Arc::ptr_eq(held, layer))
            && self.remove(&layer.block_hash)
    }

    /// Records (or replaces) the speculative archive reverse-diff layer for `layer.block_hash`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn insert(&mut self, layer: ArchiveCommitLayer) {
        let empty = FxHashSet::default();
        self.insert_with_protected(layer, &empty);
    }

    /// Records (or replaces) the speculative archive reverse-diff layer without evicting any
    /// existing entries (used below cap or fail-closed when active lineage cannot be verified).
    pub(crate) fn insert_without_evicting(&mut self, layer: ArchiveCommitLayer) {
        let hash = layer.block_hash;
        let number = layer.block_number;
        self.remove(&hash);
        self.bytes = self.bytes.saturating_add(layer_bytes(&layer));
        self.by_hash.insert(hash, Arc::new(layer));
        self.by_number.entry(number).or_default().push(hash);
    }

    /// Records (or replaces) the speculative archive reverse-diff layer for `layer.block_hash`,
    /// enforcing [`MAX_SPECULATIVE_V6_ARCHIVE_LAYERS`] without ever evicting `layer.block_hash`
    /// or any block hash in `protected` (such as EthrexDB's active unsealed lineage).
    pub(crate) fn insert_with_protected(
        &mut self,
        layer: ArchiveCommitLayer,
        protected: &FxHashSet<BlockHash>,
    ) {
        let hash = layer.block_hash;
        self.insert_without_evicting(layer);
        // Defensive memory bound: if speculative side forks pile up far beyond the v6 rollback
        // window, first prune unprotected excess sibling hashes at multiply occupied heights,
        // and only drop unprotected single-entry heights if still strictly above the cap.
        while self.by_hash.len() > MAX_SPECULATIVE_V6_ARCHIVE_LAYERS {
            let evictable = |hashes: &[BlockHash]| {
                hashes
                    .iter()
                    .rev()
                    .find(|&&h| h != hash && !protected.contains(&h))
                    .copied()
            };
            let multi_candidate = self
                .by_number
                .values()
                .rev()
                .filter(|hashes| hashes.len() > 1)
                .find_map(|hashes| evictable(hashes));
            if let Some(evicted_hash) = multi_candidate {
                self.remove(&evicted_hash);
                continue;
            }
            let single_candidate = self
                .by_number
                .iter()
                .rev()
                .find_map(|(&h_num, hashes)| Some((h_num, evictable(hashes)?)));
            let Some((evicted_num, evicted_hash)) = single_candidate else {
                break;
            };
            tracing::warn!(
                evicted_height = evicted_num,
                evicted_hash = %evicted_hash,
                buffered = self.by_hash.len(),
                "Speculative v6 archive buffer reached cap; evicting highest unprotected layer"
            );
            self.remove(&evicted_hash);
        }
    }

    /// Returns the buffered speculative archive layer for `block_hash`, if present.
    pub(crate) fn get(&self, block_hash: &BlockHash) -> Option<&Arc<ArchiveCommitLayer>> {
        self.by_hash.get(block_hash)
    }

    /// Returns every distinct hashed storage slot (`H256`) touched by any speculative layer in
    /// memory for `hashed_address`, used during wipe-safe storage enumeration on EthrexDB v6.
    pub(crate) fn collect_known_slots_in_flight(
        &self,
        hashed_address: H256,
        out: &mut FxHashSet<H256>,
    ) {
        let prefix = storage_trie_prefix(hashed_address);
        for layer in self.by_hash.values() {
            for (key, _) in &layer.storage_flat_diff {
                if let Some(slot_hash) = extract_slot_hash_from_flat_key(&prefix, key) {
                    out.insert(slot_hash);
                }
            }
        }
    }

    /// Evicts all speculative layers (including orphaned siblings) at heights `<= block_number`.
    pub(crate) fn evict_through(&mut self, block_number: BlockNumber) {
        let keep = self.by_number.split_off(&block_number.saturating_add(1));
        let evicted = std::mem::replace(&mut self.by_number, keep);
        for hash in evicted.into_values().flatten() {
            if let Some(layer) = self.by_hash.remove(&hash) {
                self.bytes = self.bytes.saturating_sub(layer_bytes(&layer));
            }
        }
    }

    /// Clears all buffered speculative layers (e.g. after full recovery rewind).
    pub(crate) fn clear(&mut self) {
        self.by_hash.clear();
        self.by_number.clear();
        self.bytes = 0;
    }
}

/// Commits an attached archive ahead of every EthrexDB checkpoint (see the module documentation).
/// The [`Store`] shares its state, and the backend holds it, so it holds neither.
#[derive(Debug)]
pub(crate) struct V6ArchiveCheckpoints {
    pub(crate) archive: Arc<dyn ArchiveBackend>,
    /// Reverse diffs of the blocks above the durable head. Leaf lock.
    pub(crate) layers: Arc<Mutex<SpeculativeV6ArchiveBuffer>>,
    /// Held by a checkpoint from its start to its end, and by whatever replaces the database or
    /// checks that the archive is still empty in order to. Taken before every backend lock.
    pub(crate) gate: Arc<Mutex<()>>,
    /// Raised when a checkpoint failed after the archive committed its blocks.
    pub(crate) indeterminate: Arc<AtomicBool>,
    /// Raised while the archive has not been brought to an activated pivot.
    pub(crate) pivot_pending: Arc<AtomicBool>,
    pub(crate) snap_recovery_latched: Arc<AtomicBool>,
    pub(crate) journal_pruning_paused: Arc<AtomicBool>,
    pub(crate) replay_prune_lock: Arc<Mutex<()>>,
}

/// A canonical block about to be sealed.
struct SealedBlock {
    number: BlockNumber,
    hash: BlockHash,
    state_root: H256,
}

impl V6ArchiveCheckpoints {
    /// Refuses a checkpoint while the archive cannot be told apart from one that lacks blocks or
    /// holds some of another chain.
    fn check_not_fenced(&self) -> Result<(), StoreError> {
        let fenced = |reason: &str| {
            Err(StoreError::Custom(format!(
                "v6 archive checkpoint fenced {reason}"
            )))
        };
        if self.indeterminate.load(Ordering::Acquire) {
            return fenced(
                "after prior indeterminate EthrexDB checkpoint error; restart required to reconcile durable root",
            );
        }
        if self.pivot_pending.load(Ordering::Acquire) {
            return fenced("while archive pivot installation is pending");
        }
        if self.snap_recovery_latched.load(Ordering::Acquire) {
            return fenced("while Snap recovery is in progress");
        }
        Ok(())
    }

    /// The hash of the durable head and the canonical blocks above it up to the target, oldest
    /// first, each the parent of the next. Read through one snapshot, and checked to be canonical
    /// and to descend from the durable head, so that no two branches can be spliced.
    fn blocks_to_seal(
        seal: &CheckpointSeal<'_>,
    ) -> Result<(BlockHash, Vec<SealedBlock>), StoreError> {
        let (durable_number, durable_hash, _) = seal.durable;
        let (target_number, target_hash) = seal.target;
        let view = seal.history.begin_snapshot_read()?;
        let canonical_hash = |number: BlockNumber| {
            view.get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
                .map(|bytes| H256::decode(&bytes).map_err(StoreError::from))
                .transpose()
        };
        // EthrexDB learns the genesis hash with the first block it commits.
        let durable_hash = if durable_number == 0 && durable_hash.is_zero() {
            canonical_hash(0)?.unwrap_or(durable_hash)
        } else {
            durable_hash
        };

        let mut blocks = Vec::new();
        let mut hash = target_hash;
        let mut number = target_number;
        while number > durable_number {
            let canonical = canonical_hash(number)?;
            if canonical != Some(hash) {
                return Err(StoreError::Custom(format!(
                    "v6 archive checkpoint: block {number} ({hash:#x}) is not canonical (canonical={canonical:?})"
                )));
            }
            let header = view.get(HEADERS, &hash.encode_to_vec())?.ok_or_else(|| {
                StoreError::Custom(format!(
                    "v6 archive checkpoint: missing header {number} ({hash:#x})"
                ))
            })?;
            let header = BlockHeader::decode(&header)?;
            if header.number != number {
                return Err(StoreError::Custom(format!(
                    "v6 archive checkpoint: header height mismatch (expected {number}, got {})",
                    header.number
                )));
            }
            blocks.push(SealedBlock {
                number,
                hash,
                state_root: header.state_root,
            });
            hash = header.parent_hash;
            number -= 1;
        }
        if !durable_hash.is_zero() && hash != durable_hash {
            return Err(StoreError::Custom(format!(
                "v6 archive checkpoint: target {target_number} ({target_hash:#x}) does not descend from durable head {durable_number} ({durable_hash:#x}, parent={hash:#x})"
            )));
        }
        blocks.reverse();
        Ok((durable_hash, blocks))
    }

    /// Fails unless the archive's coverage reaches the durable head, or starts there, so that a
    /// failed pivot installation can never leave a gap in it.
    fn check_archive_reaches(&self, durable_number: BlockNumber) -> Result<(), StoreError> {
        let highest = self.archive.highest_archived_block()?;
        let lowest = self.archive.oldest_archived_block()?;
        let aligned = match highest {
            Some(highest) => highest >= durable_number,
            None => {
                lowest.is_none_or(|lowest| lowest == durable_number)
                    && (durable_number == 0 || lowest == Some(durable_number))
            }
        };
        if aligned {
            return Ok(());
        }
        Err(StoreError::Custom(format!(
            "v6 archive checkpoint discontinuity: EthrexDB durable base is block {durable_number}, \
             but archive bounds are ({lowest:?}..={highest:?}); refusing to advance EthrexDB"
        )))
    }

    /// The reverse diffs of `blocks`, failing if any is missing.
    fn layers_of(
        &self,
        blocks: &[SealedBlock],
    ) -> Result<Vec<Arc<ArchiveCommitLayer>>, StoreError> {
        let buffered = self.layers.lock().map_err(|_| StoreError::LockError)?;
        blocks
            .iter()
            .map(|block| {
                buffered.get(&block.hash).cloned().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "v6 archive checkpoint: missing speculative archive layer of block {} ({:#x}); refusing to advance EthrexDB ahead of archive",
                        block.number, block.hash
                    ))
                })
            })
            .collect()
    }

    /// The Merkle commitments a proof-capable archive keeps for `blocks`: the depth-3 ones at the
    /// checkpoints of its stride, and of genesis with its first commit, and a root summary of
    /// every other block. Taken before the seal, while EthrexDB still holds each block's state.
    fn native_merkle_batch(
        &self,
        seal: &CheckpointSeal<'_>,
        durable_hash: BlockHash,
        blocks: &[SealedBlock],
        layers: &[Arc<ArchiveCommitLayer>],
    ) -> Result<Option<NativeMerkleCommitBatch>, StoreError> {
        let archive = self.archive.as_ref();
        if !archive.supports_proofs() {
            return Ok(None);
        }
        let stride = archive.deferred_merkle_stride().unwrap_or(4096).max(1);
        let mut batch = NativeMerkleCommitBatch::default();

        let (durable_number, stored_hash, durable_root) = seal.durable;
        if durable_number == 0 && archive.highest_archived_block()?.is_none() {
            let genesis = (seal.state_of)(stored_hash, durable_root)?;
            batch
                .checkpoints
                .push(Store::capture_v6_native_merkle_snapshot(
                    0,
                    durable_hash,
                    durable_root,
                    genesis.as_ref(),
                )?);
        }

        for (block, layer) in blocks.iter().zip(layers) {
            let block_number = block.number;
            let is_checkpoint = block_number.is_multiple_of(stride);
            if !is_checkpoint && block.state_root == layer.parent_state_root {
                batch
                    .block_roots
                    .push(NativeMerkleBlockRootInput::SameAsParent { block_number });
                continue;
            }
            let state = (seal.state_of)(block.hash, block.state_root)?;
            if !is_checkpoint
                && let Some(level1) = state.extract_v6_state_level1_anchors()?
                && let Some(encoded) = archive.encode_native_block_root_summary_from_level1(
                    block_number,
                    block.state_root,
                    &level1,
                )?
            {
                batch
                    .block_roots
                    .push(NativeMerkleBlockRootInput::PreEncodedSummary {
                        block_number,
                        encoded,
                    });
                continue;
            }
            let snapshot = Store::capture_v6_native_merkle_snapshot(
                block_number,
                block.hash,
                block.state_root,
                state.as_ref(),
            )?;
            if is_checkpoint {
                batch.checkpoints.push(snapshot);
            } else if let Some(encoded) = archive.encode_native_block_root_summary(&snapshot)? {
                // Release the 4,096-bucket snapshot immediately and keep only the compact
                // verified depth-1 summary (~560 bytes) for the batch commit.
                batch
                    .block_roots
                    .push(NativeMerkleBlockRootInput::PreEncodedSummary {
                        block_number,
                        encoded,
                    });
            } else {
                batch
                    .block_roots
                    .push(NativeMerkleBlockRootInput::Snapshot(snapshot));
            }
        }
        Ok(Some(batch))
    }

    /// Prunes `FULLSYNC_REPLAY` rows safely covered by both EthrexDB's durable head and Archive.
    fn prune_fullsync_replay(&self, seal: &CheckpointSeal<'_>) -> Result<(), StoreError> {
        let (target_number, _) = seal.target;
        let archived = self
            .archive
            .highest_archived_block()?
            .or(Some(target_number));
        let mut tx = seal.history.begin_write()?;
        let staged = crate::packed_history::stage_replay_prune(
            seal.history,
            tx.as_mut(),
            Some(target_number),
            Some(seal.target),
            archived,
            &self.journal_pruning_paused,
            &self.replay_prune_lock,
            true,
        )?;
        if staged.is_some() {
            tx.commit()?;
        }
        Ok(())
    }
}

impl CheckpointArchiveHook for V6ArchiveCheckpoints {
    fn enter(&self) -> Result<MutexGuard<'_, ()>, StoreError> {
        self.gate.lock().map_err(|_| StoreError::LockError)
    }

    fn wants_checkpoint(&self) -> bool {
        self.layers
            .lock()
            .is_ok_and(|layers| layers.is_nearly_full())
    }

    fn before_superblock_seal(
        &self,
        seal: &CheckpointSeal<'_>,
    ) -> Result<ArchiveSealToken, StoreError> {
        self.check_not_fenced()?;
        let (durable_number, _, _) = seal.durable;
        let (target_number, _) = seal.target;
        if target_number <= durable_number {
            return Ok(ArchiveSealToken::default());
        }
        let (durable_hash, blocks) = Self::blocks_to_seal(seal)?;
        self.check_archive_reaches(durable_number)?;
        let layers = self.layers_of(&blocks)?;
        let native_merkle = self.native_merkle_batch(seal, durable_hash, &blocks, &layers)?;
        let layers: Vec<ArchiveCommitLayerRef<'_>> =
            layers.iter().map(|layer| layer.as_ref().into()).collect();
        // `disk_edge_block = Some(durable_number)` keeps everything above the durable head from
        // being pruned before EthrexDB seals the target, while `irreversible_upto` tells that
        // blocks sealed by EthrexDB's durable `RootPage` cannot be unwound by a later live reorg.
        // That routes transient changed-keys records into `pending_rollback.bin` instead of
        // churning `block_reverse_index` with `CHANGES_TAG` writes and tombstones, and keeps
        // `reconcile_to` able to roll these very blocks back after a crash.
        self.archive.on_before_commit_with_native_merkle(
            None,
            &layers,
            Some(durable_number),
            Some(target_number),
            native_merkle.as_ref(),
        )?;
        Ok(ArchiveSealToken::new(Arc::clone(&self.indeterminate)))
    }

    fn after_superblock_seal(
        &self,
        seal: &CheckpointSeal<'_>,
        token: ArchiveSealToken,
        seal_result: &Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let (target_number, target_hash) = seal.target;
        if let Err(err) = seal_result {
            // EthrexDB may have written the new root page before failing its final `sync_data()`,
            // so either root page may win on reopen. Keep the archived blocks and their layers,
            // and refuse further checkpoints, so that startup can match the archive to either.
            self.indeterminate.store(true, Ordering::SeqCst);
            warn!(
                durable_number = seal.durable.0,
                target_number,
                target_hash = %target_hash,
                error = %err,
                "Indeterminate EthrexDB v6 checkpoint error after Archive RocksDB commit; preserving archive suffix and fencing further checkpoints until restart reconciliation"
            );
            return Ok(());
        }
        token.settle();
        self.archive.on_after_commit(None)?;
        self.layers
            .lock()
            .map_err(|_| StoreError::LockError)?
            .evict_through(target_number);
        if let Err(err) = self.prune_fullsync_replay(seal) {
            warn!(
                error = %err,
                target_number,
                "Non-fatal error pruning FULLSYNC_REPLAY after v6 archive checkpoint"
            );
        }
        Ok(())
    }
}

/// Decodes the 32-byte hashed storage slot key from a 131-byte on-disk `STORAGE_FLATKEYVALUE` key
/// (`66-byte account prefix || 64 nibbles of hashed_slot || 0x10 leaf marker`) when its prefix
/// matches `account_prefix`.
pub(crate) fn extract_slot_hash_from_flat_key(
    account_prefix: &[u8; 66],
    on_disk_key: &[u8],
) -> Option<H256> {
    if on_disk_key.len() != 131
        || !on_disk_key.starts_with(account_prefix)
        || on_disk_key[130] != 16
    {
        return None;
    }
    let nibbles = &on_disk_key[66..130];
    let mut bytes = [0u8; 32];
    for (i, &[hi, lo]) in nibbles.as_chunks::<2>().0.iter().enumerate() {
        if hi >= 16 || lo >= 16 {
            return None;
        }
        bytes[i] = (hi << 4) | lo;
    }
    Some(H256::from(bytes))
}

/// Reconciles an attached [`ArchiveBackend`] with EthrexDB v6's durable head on startup.
pub(crate) fn reconcile_v6_archive_on_startup(
    archive: &dyn ArchiveBackend,
    durable_head_number: BlockNumber,
    durable_head_hash: BlockHash,
) -> Result<(), StoreError> {
    archive.reconcile_to(durable_head_number, Some(durable_head_hash))
}

/// Builds a complete, wipe-safe reverse flat diff [`ArchiveCommitLayer`] for one block executed
/// against an inline-Merkle v2 (`ethrexdb`) parent snapshot.
///
/// Captures the exact pre-block values from `parent_snapshot` (at `parent_state_root`) for:
/// - every modified, created, removed, or storage-updated account,
/// - every explicitly written storage slot, and
/// - every non-zero pre-block storage slot of any account whose storage was wiped
///   (`removed_storage` or `removed` with a non-empty pre-block storage root), enumerated via
///   `archive.known_storage_slot_hashes`, in-flight speculative layers, and genesis storage slots.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_v6_archive_layer(
    block_number: BlockNumber,
    block_hash: BlockHash,
    parent_state_root: H256,
    updates: &[AccountUpdate],
    parent_snapshot: &dyn StorageReadView,
    archive: &dyn ArchiveBackend,
    speculative_buf: &Mutex<SpeculativeV6ArchiveBuffer>,
    genesis_storage_slots: &FxHashMap<H256, Vec<H256>>,
) -> Result<ArchiveCommitLayer, StoreError> {
    // Deduplicate raw addresses & storage keys once and batch-hash with SIMD Keccak when
    // EthrexDB is enabled, eliminating duplicate `keccak(addr)` and scalar slot hashing on
    // `merkle-coord`'s critical path.
    let mut addr_hashes: FxHashMap<Address, H256> =
        FxHashMap::with_capacity_and_hasher(updates.len(), Default::default());
    let mut raw_addrs: Vec<Address> = Vec::with_capacity(updates.len());
    let mut total_slots_est = 0usize;
    for update in updates {
        total_slots_est = total_slots_est.saturating_add(update.added_storage.len());
        if addr_hashes.insert(update.address, H256::zero()).is_none() {
            raw_addrs.push(update.address);
        }
    }
    #[cfg(feature = "ethrexdb")]
    if raw_addrs.len() >= 4 {
        let inputs: Vec<&[u8]> = raw_addrs.iter().map(|a| a.0.as_slice()).collect();
        let mut out = vec![ethrexdb::H256::ZERO; raw_addrs.len()];
        ethrexdb::keccak256_batch(&inputs, &mut out);
        for (addr, h) in raw_addrs.iter().zip(out) {
            addr_hashes.insert(*addr, H256::from(h.0));
        }
    } else {
        for &addr in &raw_addrs {
            addr_hashes.insert(addr, keccak(addr));
        }
    }
    #[cfg(not(feature = "ethrexdb"))]
    for &addr in &raw_addrs {
        addr_hashes.insert(addr, keccak(addr));
    }

    let mut slot_hashes: FxHashMap<H256, H256> =
        FxHashMap::with_capacity_and_hasher(total_slots_est, Default::default());
    let mut raw_slots: Vec<H256> = Vec::with_capacity(total_slots_est);
    for update in updates {
        for &slot_key in update.added_storage.keys() {
            if slot_hashes.insert(slot_key, H256::zero()).is_none() {
                raw_slots.push(slot_key);
            }
        }
    }
    #[cfg(feature = "ethrexdb")]
    if raw_slots.len() >= 4 {
        let inputs: Vec<&[u8]> = raw_slots.iter().map(|s| s.0.as_slice()).collect();
        let mut out = vec![ethrexdb::H256::ZERO; raw_slots.len()];
        ethrexdb::keccak256_batch(&inputs, &mut out);
        for (slot_key, h) in raw_slots.iter().zip(out) {
            slot_hashes.insert(*slot_key, H256::from(h.0));
        }
    } else {
        for &slot_key in &raw_slots {
            slot_hashes.insert(slot_key, keccak(slot_key));
        }
    }
    #[cfg(not(feature = "ethrexdb"))]
    for &slot_key in &raw_slots {
        slot_hashes.insert(slot_key, keccak(slot_key));
    }

    let mut touched_slots: FxHashSet<(H256, H256)> =
        FxHashSet::with_capacity_and_hasher(total_slots_est, Default::default());
    let mut wiped_accounts: FxHashSet<H256> = FxHashSet::default();
    for update in updates {
        let acct_hash = addr_hashes[&update.address];
        if update.removed_storage || update.removed {
            wiped_accounts.insert(acct_hash);
        }
        for &slot_key in update.added_storage.keys() {
            touched_slots.insert((acct_hash, slot_hashes[&slot_key]));
        }
    }

    // 1. Batch-read pre-block account states from the pinned parent snapshot.
    let mut acct_entries: Vec<(H256, Vec<u8>)> = Vec::with_capacity(raw_addrs.len());
    for addr in raw_addrs {
        let acct_hash = addr_hashes[&addr];
        let key = account_leaf_key(&acct_hash).to_vec();
        acct_entries.push((acct_hash, key));
    }
    let acct_key_slices: Vec<&[u8]> = acct_entries.iter().map(|(_, k)| k.as_slice()).collect();
    let acct_values = parent_snapshot.multi_get(ACCOUNT_FLATKEYVALUE, &acct_key_slices);

    let mut account_flat_diff: Vec<ReverseDiffEntry> = Vec::with_capacity(acct_entries.len());
    // Only enumerate wiped slots for accounts that actually had non-empty storage before this block.
    let mut wiped_with_storage: Vec<H256> = Vec::new();
    for ((acct_hash, key), val_res) in acct_entries.into_iter().zip(acct_values) {
        let prev = val_res?;
        if wiped_accounts.contains(&acct_hash)
            && let Some(ref rlp) = prev
        {
            let acct_state = AccountState::decode(rlp)?;
            if acct_state.storage_root != *EMPTY_TRIE_HASH {
                wiped_with_storage.push(acct_hash);
            }
        }
        account_flat_diff.push((key, prev));
    }

    // 2. For every wiped account that held non-empty pre-block storage, prefer native generation-
    //    isolated prefix enumeration from the pinned parent snapshot (exact even after SnapSync);
    //    fall back to committed archive history + speculative buffer + genesis slots otherwise.
    let mut direct_wiped_diffs: Vec<ReverseDiffEntry> = Vec::new();
    let mut wiped_candidate_keys: Vec<Vec<u8>> = Vec::new();
    for acct_hash in wiped_with_storage {
        let mut native_entries: Vec<ReverseDiffEntry> = Vec::new();
        let handled =
            parent_snapshot.visit_flat_storage_prefix(acct_hash, &[], &mut |slot_hash, val| {
                if !val.is_zero() && !touched_slots.contains(&(acct_hash, slot_hash)) {
                    let key = crate::layering::prefixed_storage_leaf_key(&acct_hash, &slot_hash.0)
                        .to_vec();
                    native_entries.push((key, Some(val.encode_to_vec())));
                }
                Ok(())
            })?;
        if handled {
            direct_wiped_diffs.extend(native_entries);
            continue;
        }
        let mut candidates: FxHashSet<H256> = FxHashSet::default();
        for slot_hash in archive.known_storage_slot_hashes(acct_hash)? {
            candidates.insert(slot_hash);
        }
        {
            let buf = speculative_buf.lock().map_err(|_| StoreError::LockError)?;
            buf.collect_known_slots_in_flight(acct_hash, &mut candidates);
        }
        if let Some(genesis_slots) = genesis_storage_slots.get(&acct_hash) {
            for &slot_hash in genesis_slots {
                candidates.insert(slot_hash);
            }
        }
        for slot_hash in candidates {
            if !touched_slots.contains(&(acct_hash, slot_hash)) {
                let key =
                    crate::layering::prefixed_storage_leaf_key(&acct_hash, &slot_hash.0).to_vec();
                wiped_candidate_keys.push(key);
            }
        }
    }

    // 3. Batch-read pre-block values for explicitly touched slots (record both Some and None).
    let mut touched_slot_keys: Vec<Vec<u8>> = Vec::with_capacity(touched_slots.len());
    for (acct_hash, slot_hash) in touched_slots {
        let key = crate::layering::prefixed_storage_leaf_key(&acct_hash, &slot_hash.0).to_vec();
        touched_slot_keys.push(key);
    }
    let touched_key_slices: Vec<&[u8]> = touched_slot_keys.iter().map(Vec::as_slice).collect();
    let touched_values = parent_snapshot.multi_get(STORAGE_FLATKEYVALUE, &touched_key_slices);

    let mut storage_flat_diff: Vec<ReverseDiffEntry> = Vec::with_capacity(
        touched_slot_keys.len() + direct_wiped_diffs.len() + wiped_candidate_keys.len(),
    );
    for (key, val_res) in touched_slot_keys.into_iter().zip(touched_values) {
        storage_flat_diff.push((key, val_res?));
    }
    storage_flat_diff.extend(direct_wiped_diffs);

    // 4. Batch-read wiped candidate slots; only keep those that actually held a non-zero value
    //    before this block (absent/zero slots were unaffected by the wipe).
    if !wiped_candidate_keys.is_empty() {
        let wiped_key_slices: Vec<&[u8]> = wiped_candidate_keys.iter().map(Vec::as_slice).collect();
        let wiped_values = parent_snapshot.multi_get(STORAGE_FLATKEYVALUE, &wiped_key_slices);
        for (key, val_res) in wiped_candidate_keys.into_iter().zip(wiped_values) {
            if let Some(prev) = val_res? {
                storage_flat_diff.push((key, Some(prev)));
            }
        }
    }

    Ok(ArchiveCommitLayer {
        block_number,
        block_hash,
        parent_state_root,
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff,
        storage_flat_diff,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_slot_hash_round_trips_storage_flat_key() {
        let acct = H256::repeat_byte(0xab);
        let slot = H256::from_low_u64_be(0x0123_4567_89ab_cdef);
        let prefix = storage_trie_prefix(acct);
        let key = crate::layering::prefixed_storage_leaf_key(&acct, &slot.0);
        assert_eq!(key.len(), 131);
        assert_eq!(extract_slot_hash_from_flat_key(&prefix, &key), Some(slot));

        let other_prefix = storage_trie_prefix(H256::repeat_byte(0xcd));
        assert_eq!(extract_slot_hash_from_flat_key(&other_prefix, &key), None);
    }

    fn dummy_layer(block_number: BlockNumber, block_hash: BlockHash) -> ArchiveCommitLayer {
        ArchiveCommitLayer {
            block_number,
            block_hash,
            parent_state_root: H256::zero(),
            account_trie_diff: Vec::new(),
            storage_trie_diff: Vec::new(),
            account_flat_diff: Vec::new(),
            storage_flat_diff: Vec::new(),
        }
    }

    /// A layer that takes roughly `size` bytes.
    fn layer_of(
        block_number: BlockNumber,
        block_hash: BlockHash,
        size: usize,
    ) -> ArchiveCommitLayer {
        ArchiveCommitLayer {
            storage_flat_diff: vec![(vec![1; 131], Some(vec![2; 32])); size / 256],
            account_flat_diff: vec![(vec![3; 65], None)],
            ..dummy_layer(block_number, block_hash)
        }
    }

    /// The bytes held SHALL be those of the layers held after every way in and out.
    #[test]
    fn buffered_bytes_follow_the_layers() {
        let hash = H256::from_low_u64_be;
        let held = |buf: &SpeculativeV6ArchiveBuffer| {
            let bytes: usize = buf.by_hash.values().map(|layer| layer_bytes(layer)).sum();
            assert_eq!(buf.bytes, bytes);
            assert_eq!(
                buf.by_number.values().map(Vec::len).sum::<usize>(),
                buf.by_hash.len()
            );
            bytes
        };
        let mut buf = SpeculativeV6ArchiveBuffer::new(1 << 20);
        buf.insert(layer_of(1, hash(1), 10_000));
        let small = held(&buf);
        assert!((9_000..15_000).contains(&small), "{small}");
        // The same block again, larger, then at another height.
        buf.insert_without_evicting(layer_of(1, hash(1), 40_000));
        assert!(held(&buf) > 3 * small);
        buf.insert(layer_of(2, hash(1), 10_000));
        assert_eq!(held(&buf), small);
        for number in 1..=6 {
            buf.insert(layer_of(number, hash(10 + number), 1_000 * number as usize));
            buf.insert(layer_of(number, hash(20 + number), 2_000));
        }
        held(&buf);
        assert!(buf.remove(&hash(13)));
        held(&buf);
        // A layer listed before its block got another one takes neither with it.
        let listed: FxHashMap<_, _> = buf
            .layers()
            .into_iter()
            .map(|layer| (layer.block_hash, layer))
            .collect();
        assert_eq!(listed.len(), buf.len());
        buf.insert(layer_of(4, hash(14), 5_000));
        assert!(!buf.remove_layer(&listed[&hash(14)]));
        assert!(buf.get(&hash(14)).is_some());
        assert!(buf.remove_layer(&listed[&hash(24)]));
        assert!(buf.get(&hash(24)).is_none());
        held(&buf);
        buf.evict_through(4);
        assert_eq!(buf.len(), 4);
        held(&buf);
        for i in 0..MAX_SPECULATIVE_V6_ARCHIVE_LAYERS as u64 + 5 {
            buf.insert(layer_of(100 + i % 7, hash(1_000 + i), 300));
        }
        assert_eq!(buf.len(), MAX_SPECULATIVE_V6_ARCHIVE_LAYERS);
        held(&buf);
        buf.clear();
        assert_eq!(held(&buf), 0);
        assert!(buf.check_has_room().is_ok() && !buf.is_nearly_full());
    }

    /// Large layers SHALL spend the budget long before there are as many as may be held, asking
    /// for a checkpoint first; sealing their blocks SHALL free it again.
    #[test]
    fn large_layers_spend_the_byte_budget_long_before_the_layer_cap() {
        let budget = 4 << 20;
        let mut buf = SpeculativeV6ArchiveBuffer::new(budget);
        let mut asked_at = None;
        let mut number = 0;
        while buf.check_has_room().is_ok() && number < MAX_SPECULATIVE_V6_ARCHIVE_LAYERS as u64 {
            number += 1;
            buf.insert(layer_of(number, H256::from_low_u64_be(number), 100_000));
            if buf.is_nearly_full() {
                asked_at.get_or_insert(number);
            }
        }
        assert!((MAX_SPECULATIVE_V6_ARCHIVE_LAYERS / 50) as u64 > number);
        assert!(asked_at.is_some_and(|asked_at| asked_at < number));
        assert!(buf.bytes < budget + 200_000);
        assert!(matches!(
            buf.check_has_room(),
            Err(StoreError::ArchiveBufferFull { used, budget: max }) if used >= max && max == budget
        ));
        buf.evict_through(number / 2);
        assert!(buf.check_has_room().is_ok() && !buf.is_nearly_full());

        // A budget no layer fits in still takes one at a time.
        let mut buf = SpeculativeV6ArchiveBuffer::new(0);
        assert!(buf.check_has_room().is_ok());
        buf.insert(layer_of(1, H256::zero(), 1_000));
        assert!(buf.check_has_room().is_err());
    }

    #[test]
    fn speculative_buffer_remove_and_protected_eviction_preserve_active_lineage() {
        let mut buf = SpeculativeV6ArchiveBuffer::default();
        let rejected = H256::from_low_u64_be(999_999);
        buf.insert(dummy_layer(5, rejected));
        assert!(buf.get(&rejected).is_some());
        assert!(buf.remove(&rejected));
        assert!(buf.get(&rejected).is_none());
        assert!(!buf.remove(&rejected));
        assert_eq!(buf.len(), 0);

        // Fill the buffer to capacity with unprotected side-fork siblings at heights 1..=200
        // alongside protected active-lineage blocks at the same heights.
        let mut protected = FxHashSet::default();
        for h in 1..=200u64 {
            let canonical_hash = H256::from_low_u64_be(10_000 + h);
            protected.insert(canonical_hash);
            buf.insert_with_protected(dummy_layer(h, canonical_hash), &protected);
        }
        // Insert > MAX_SPECULATIVE_V6_ARCHIVE_LAYERS unprotected side forks at overlapping heights,
        // including inserting a protected hash AFTER unprotected siblings at the same height.
        for i in 0..(MAX_SPECULATIVE_V6_ARCHIVE_LAYERS + 32) {
            let h = 1 + (i as u64 % 200);
            let fork_hash = H256::from_low_u64_be(1_000_000 + i as u64);
            buf.insert_with_protected(dummy_layer(h, fork_hash), &protected);
        }
        let latest_valid = H256::from_low_u64_be(20_000);
        protected.insert(latest_valid);
        buf.insert_with_protected(dummy_layer(200, latest_valid), &protected);

        assert_eq!(buf.len(), MAX_SPECULATIVE_V6_ARCHIVE_LAYERS);
        for h in 1..=200u64 {
            let canonical_hash = H256::from_low_u64_be(10_000 + h);
            assert!(
                buf.get(&canonical_hash).is_some(),
                "protected active-lineage layer at height {h} must never be evicted"
            );
        }
        assert!(
            buf.get(&latest_valid).is_some(),
            "newly inserted valid sibling must never be evicted"
        );
    }
}
