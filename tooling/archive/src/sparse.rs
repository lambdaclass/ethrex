//! Sparse archives ([`ArchiveMode::Sparse`](crate::ArchiveMode::Sparse)): flat values for
//! every block, trie nodes only as of checkpoint blocks, and the tries of every other block
//! rebuilt from the nearest checkpoint when they are read.
//!
//! ## What is kept
//!
//! Blocks are grouped into intervals of `stride` blocks: block `b` belongs to the interval
//! that starts after checkpoint `C(b) = ((b - 1) / stride) * stride`. A full archive records,
//! for every block, the value each trie node the block changed held before it. A sparse
//! archive records it only at the first block of each interval that changed the node. No
//! block of the interval changed the node before that one, so the value recorded is the node
//! as of the interval's checkpoint. A history lookup at a checkpoint (the first change after
//! it) then finds what it finds in a full archive, and the tries of checkpoint blocks are read
//! directly.
//!
//! [`FLAT_CHANGES_TAG`] records name the accounts and storage slots whose flat values blocks
//! changed: one per block near the chain head, one per chunk of a commit for blocks no deep
//! reorg can unwind (see [`crate::index::flat_changes_chunk_size`]). Unlike the changed-keys records, which only
//! serve rolling a block back, these are never dropped.
//!
//! ## Tries at other blocks
//!
//! The account trie of block `B` is rebuilt from the trie of the checkpoint `C` nearest to it,
//! before or after it: every account a block between the two changed takes its value at `B`,
//! read from flat history, and the root this gives must be `B`'s state root. The records that
//! name the changed accounts cover whole chunks of blocks, so they name more than changed
//! between the two; flat history tells which of those did (see
//! [`HistoryReader::lookup_changed_between`]), and only those are read and applied. The nodes
//! the rebuild produces form an overlay; every other node is the same at `B` as at `C`, and is
//! read at `C`. A storage trie is rebuilt the same way, for its account alone, and checked
//! against the account's storage root at `B`.
//!
//! The lowest block the archive serves and the disk edge are checkpoints too: the first
//! archived block's pre-images give the state at the lowest one, and the disk holds the
//! state at the edge.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex, OnceLock, PoisonError},
    time::Instant,
};

use ethrex_common::{
    H256,
    seeded_hash::{SeededHashMap, SeededHashSet},
    types::{AccountState, BlockNumber},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{UNCOMPUTED_STORAGE_ROOT, error::StoreError};
use ethrex_trie::{EMPTY_TRIE_HASH, Nibbles, Node, NodeRef, Trie, TrieDB, TrieError};
use rayon::prelude::*;
use rocksdb::ReadOptions;
use tracing::warn;

use crate::{
    index::{
        FLAT_CHANGES_TAG, FlatChanges, HEADER_TAG, HistoryCf, decode_flat_changes,
        decode_index_key, index_key,
    },
    lookup::{HistoryReader, live_state_root},
    metrics,
    snapshot::ArchiveSnapshot,
    store::{BLOCK_REVERSE_INDEX, RocksDbArchiveStore},
    view::{ArchiveTrieDB, account_leaf_key, hashed_storage_leaf_key},
};

/// Blocks between two checkpoints of a sparse archive, unless chosen otherwise when it is
/// created. An archive keeps the stride it was created with (`TRIE_CHECKPOINT_STRIDE_KEY`),
/// so one created with another default opens with its own.
pub const DEFAULT_TRIE_CHECKPOINT_STRIDE: u64 = 4096;

/// Most rebuilt account tries a sparse archive keeps for later reads of the same blocks.
pub(crate) const MAX_SPARSE_OVERLAY_CACHE: usize = 16;

/// Bound on the bytes the kept account tries take together. A rebuilt trie larger than this
/// is used and dropped, never kept.
const MAX_SPARSE_OVERLAY_CACHE_BYTES: usize = 1024 * 1024 * 1024;

/// From this many changed accounts on, the account trie is rebuilt in parallel, one task per
/// first nibble.
const PARALLEL_REBUILD_THRESHOLD: usize = 256;

/// Flat keys one task looks up, through one iterator of the archive. From two tasks' worth on,
/// the reads fan out on [`sparse_io_pool`].
const KEYS_PER_READ_TASK: usize = 512;

/// From this many changed keys on, a rebuild reads the trie nodes it is about to walk level by
/// level, each level in one batch (see [`Trie::prefetch_sorted`]), rather than one node at a
/// time as it walks.
const PREFETCH_MIN_KEYS: usize = 64;

/// Length of a leaf's flat key, relative to its trie: 64 nibbles and the leaf flag.
const LEAF_KEY_LEN: usize = 65;

/// Rough heap bytes one overlay node takes beyond its path and encoding: two vector headers
/// and its slot in the map.
const NODE_OVERHEAD: usize = 64;

/// Rebuilt trie nodes by path, relative to their trie. An empty encoding marks a removed
/// node.
type Nodes = SeededHashMap<Nibbles, Vec<u8>>;

/// The root of a rebuilt trie and the nodes its changes produced.
type RebuiltTrie = (H256, Vec<(Nibbles, Vec<u8>)>);

/// A key and its value, `None` when it holds none.
type KeyAndValue<K> = (K, Option<Vec<u8>>);
/// [`KeyAndValue`]s as one list of keys and one of values.
type KeysAndValues<K> = (Vec<K>, Vec<Option<Vec<u8>>>);

/// The checkpoint the interval of block `block_number` starts after: the highest multiple of
/// `stride` below it.
pub(crate) fn checkpoint_before(block_number: BlockNumber, stride: u64) -> BlockNumber {
    let stride = stride.max(1);
    (block_number.saturating_sub(1) / stride) * stride
}

/// The checkpoint nearest to `block_number` that its tries can be rebuilt from: the stride
/// multiple below it (not below `lowest`) or the one above it (not above `disk_edge`), the
/// nearer one, the earlier on a tie. `None` when the block is a checkpoint itself, whose
/// tries trie history serves directly.
pub(crate) fn nearest_checkpoint(
    block_number: BlockNumber,
    lowest: BlockNumber,
    disk_edge: BlockNumber,
    stride: u64,
) -> Option<BlockNumber> {
    let stride = stride.max(1);
    if block_number <= lowest || block_number >= disk_edge || block_number.is_multiple_of(stride) {
        return None;
    }
    let previous = ((block_number / stride) * stride).max(lowest);
    let next = (block_number / stride)
        .checked_add(1)
        .and_then(|interval| interval.checked_mul(stride))
        .map_or(disk_edge, |aligned| aligned.min(disk_edge));
    if block_number - previous <= next - block_number {
        Some(previous)
    } else {
        Some(next)
    }
}

/// The 32 bytes that 64 nibbles spell, or `None` when there are not 64 or one is not a
/// nibble.
fn pack_nibbles(nibbles: &[u8]) -> Option<H256> {
    if nibbles.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(nibbles.as_chunks::<2>().0) {
        let [high, low] = *pair;
        if high > 0x0f || low > 0x0f {
            return None;
        }
        *byte = (high << 4) | low;
    }
    Some(H256(bytes))
}

/// The hashed address in an account's flat key: 64 nibbles and the leaf flag.
fn account_of_flat_key(key: &[u8]) -> Option<H256> {
    match key.split_last() {
        Some((&16, nibbles)) => pack_nibbles(nibbles),
        _ => None,
    }
}

/// The hashed address and hashed slot in a storage slot's flat key: the account's flat key,
/// the separator nibble 17, and the slot's 64 nibbles and leaf flag.
fn slot_of_flat_key(key: &[u8]) -> Option<(H256, H256)> {
    if key.len() != 131 {
        return None;
    }
    let (account, slot) = key.split_at(65);
    let account = account_of_flat_key(account)?;
    match slot.split_first() {
        Some((&17, slot)) => Some((account, account_of_flat_key(slot)?)),
        _ => None,
    }
}

/// The [`FlatChanges`] record of block `block_number`, whose flat diffs hold the account flat
/// keys `accounts` and the storage flat keys `storage`. Refuses a key of another shape, which
/// the record could not name.
pub(crate) fn flat_changes<'a>(
    block_number: BlockNumber,
    accounts: impl Iterator<Item = &'a [u8]>,
    storage: impl Iterator<Item = &'a [u8]>,
) -> Result<FlatChanges, StoreError> {
    let malformed = |what: &str| {
        StoreError::Custom(format!(
            "block {block_number} writes a malformed {what} flat key"
        ))
    };
    let accounts = accounts
        .map(|key| account_of_flat_key(key).ok_or_else(|| malformed("account")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut by_account: BTreeMap<H256, Vec<H256>> = BTreeMap::new();
    for key in storage {
        let (account, slot) = slot_of_flat_key(key).ok_or_else(|| malformed("storage"))?;
        by_account.entry(account).or_default().push(slot);
    }
    Ok(FlatChanges {
        accounts,
        storage: by_account.into_iter().collect(),
    })
}

/// The flat changes of several blocks merged into one record, each account and slot once.
#[derive(Debug, Default)]
pub(crate) struct MergedFlatChanges {
    accounts: SeededHashSet<H256>,
    storage: SeededHashMap<H256, SeededHashSet<H256>>,
}

impl MergedFlatChanges {
    /// Adds the changes of block `block_number`, whose flat diffs hold the account flat keys
    /// `accounts` and the storage flat keys `storage`, without a record of its own. Refuses a
    /// key of another shape, as [`flat_changes`] does.
    pub(crate) fn add_raw<'a>(
        &mut self,
        block_number: BlockNumber,
        accounts: impl Iterator<Item = &'a [u8]>,
        storage: impl Iterator<Item = &'a [u8]>,
    ) -> Result<(), StoreError> {
        let malformed = |what: &str| {
            StoreError::Custom(format!(
                "block {block_number} writes a malformed {what} flat key"
            ))
        };
        for key in accounts {
            self.accounts
                .insert(account_of_flat_key(key).ok_or_else(|| malformed("account"))?);
        }
        for key in storage {
            let (account, slot) = slot_of_flat_key(key).ok_or_else(|| malformed("storage"))?;
            self.storage.entry(account).or_default().insert(slot);
        }
        Ok(())
    }

    /// Adds the accounts and slots of the decoded record `changes`.
    pub(crate) fn add_flat_changes(&mut self, changes: FlatChanges) {
        self.accounts.extend(changes.accounts);
        for (account, slots) in changes.storage {
            self.storage.entry(account).or_default().extend(slots);
        }
    }

    /// The merged record, leaving this empty: accounts sorted, storage sorted by account and
    /// each account's slots sorted.
    pub(crate) fn take(&mut self) -> FlatChanges {
        let mut accounts: Vec<H256> = std::mem::take(&mut self.accounts).into_iter().collect();
        accounts.sort_unstable();
        let mut storage: Vec<(H256, Vec<H256>)> = std::mem::take(&mut self.storage)
            .into_iter()
            .map(|(account, slots)| {
                let mut slots: Vec<H256> = slots.into_iter().collect();
                slots.sort_unstable();
                (account, slots)
            })
            .collect();
        storage.sort_unstable_by_key(|(account, _)| *account);
        FlatChanges { accounts, storage }
    }
}

/// The trie keys a sparse archive has recorded in the interval being written, so each is
/// recorded once per interval, at the first block of the interval that changed it.
///
/// A key missing here that was recorded is recorded again, which costs space and nothing
/// else: a lookup at the checkpoint finds the earliest entry. A key present here that was not
/// recorded would leave its checkpoint value out, so the set is only kept after the write
/// that filled it landed, and rebuilt from the archive after any other outcome.
///
/// The keys are boxed slices, a pointer and a length each and no spare capacity: a long
/// interval tracks millions of them.
#[derive(Debug, Default)]
pub(crate) struct FirstTouch {
    /// The checkpoint the interval starts after; `None` before the first block.
    checkpoint: Option<BlockNumber>,
    account: SeededHashSet<Box<[u8]>>,
    storage: SeededHashSet<Box<[u8]>>,
}

impl FirstTouch {
    /// Moves to the interval of block `block_number`, forgetting the keys of another one.
    pub(crate) fn enter(&mut self, block_number: BlockNumber, stride: u64) {
        let checkpoint = checkpoint_before(block_number, stride);
        if self.checkpoint != Some(checkpoint) {
            self.checkpoint = Some(checkpoint);
            self.account.clear();
            self.storage.clear();
        }
    }

    /// Whether these are the sets of the interval of block `block_number`.
    pub(crate) fn holds_interval_of(&self, block_number: BlockNumber, stride: u64) -> bool {
        self.checkpoint == Some(checkpoint_before(block_number, stride))
    }

    /// Whether trie key `key` of `cf` changed in the current interval already.
    pub(crate) fn contains(&self, cf: HistoryCf, key: &[u8]) -> bool {
        match cf {
            HistoryCf::AccountTrie => self.account.contains(key),
            _ => self.storage.contains(key),
        }
    }

    /// Records that trie key `key` of `cf` changed in the current interval, and returns
    /// whether this is its first change there.
    pub(crate) fn first(&mut self, cf: HistoryCf, key: &[u8]) -> bool {
        let set = match cf {
            HistoryCf::AccountTrie => &mut self.account,
            _ => &mut self.storage,
        };
        if set.contains(key) {
            return false;
        }
        set.insert(Box::from(key))
    }

    /// The account trie's and the storage trie's sets, to be gone through apart: each moves
    /// between intervals on its own, as [`Self::enter`] moves both. Once both are through,
    /// [`Self::set_interval_of`] the last block they entered.
    pub(crate) fn parts(&mut self) -> (FirstTouchPart<'_>, FirstTouchPart<'_>) {
        (
            FirstTouchPart {
                checkpoint: self.checkpoint,
                keys: &mut self.account,
            },
            FirstTouchPart {
                checkpoint: self.checkpoint,
                keys: &mut self.storage,
            },
        )
    }

    /// Takes the interval of block `block_number` as the sets' own, keeping the sets: those
    /// [`Self::parts`] left after entering it.
    pub(crate) fn set_interval_of(&mut self, block_number: BlockNumber, stride: u64) {
        self.checkpoint = Some(checkpoint_before(block_number, stride));
    }
}

/// One trie's set of a [`FirstTouch`] (see [`FirstTouch::parts`]).
pub(crate) struct FirstTouchPart<'a> {
    checkpoint: Option<BlockNumber>,
    keys: &'a mut SeededHashSet<Box<[u8]>>,
}

impl FirstTouchPart<'_> {
    /// [`FirstTouch::enter`] for this set alone.
    pub(crate) fn enter(&mut self, block_number: BlockNumber, stride: u64) {
        let checkpoint = checkpoint_before(block_number, stride);
        if self.checkpoint != Some(checkpoint) {
            self.checkpoint = Some(checkpoint);
            self.keys.clear();
        }
    }

    /// [`FirstTouch::first`] for this set's trie.
    pub(crate) fn first(&mut self, key: &[u8]) -> bool {
        if self.keys.contains(key) {
            return false;
        }
        self.keys.insert(Box::from(key))
    }
}

/// The accounts and storage slots changed by any block of a range.
#[derive(Debug, Default)]
pub(crate) struct ChangeSet {
    /// Hashed addresses, sorted.
    pub(crate) accounts: Vec<H256>,
    /// Hashed slots per hashed address.
    pub(crate) storage: SeededHashMap<H256, Vec<H256>>,
}

/// Reads, through the pinned archive version `archive`, the [`FLAT_CHANGES_TAG`] records that
/// cover the blocks in `(low, high]`: a superset of what they changed.
///
/// A record keyed at block `r` covers blocks of `r`'s chunk of `chunk_size` blocks (see
/// [`crate::index::flat_changes_chunk_size`]) up to `r`, so the records covering `(low, high]` are keyed in
/// `(low, end of high's chunk]`. The extra blocks they may also cover only add accounts and
/// slots, which a rebuild sets to the value they already have. Records an archive wrote with
/// smaller chunks, each a divisor of `chunk_size`, are covered alike.
///
/// Only archives without native Merkle data rebuild tries from these records, and none of those is
/// published as segments. Fails if any are mounted, since it reads the writable database alone.
pub(crate) fn read_change_set(
    archive: &ArchiveSnapshot,
    low: BlockNumber,
    high: BlockNumber,
    chunk_size: u64,
) -> Result<ChangeSet, StoreError> {
    if archive.has_segments() {
        return Err(StoreError::Custom(
            "cannot rebuild a trie from change records over mounted segments".to_string(),
        ));
    }
    let mut accounts: SeededHashSet<H256> = SeededHashSet::default();
    let mut storage: SeededHashMap<H256, SeededHashSet<H256>> = SeededHashMap::default();
    let chunk_size = chunk_size.max(1);
    let last_covering = (high / chunk_size)
        .saturating_mul(chunk_size)
        .saturating_add(chunk_size - 1);
    let mut options = ReadOptions::default();
    // No bound past the last block there is: the records keyed at it are read too.
    if let Some(next_block) = last_covering.checked_add(1) {
        options.set_iterate_upper_bound(index_key(next_block, HEADER_TAG));
    }
    archive.with_iterator(BLOCK_REVERSE_INDEX, options, |iterator| {
        iterator.seek(index_key(low.saturating_add(1), HEADER_TAG));
        while iterator.valid() {
            let (Some(key), Some(value)) = (iterator.key(), iterator.value()) else {
                break;
            };
            if decode_index_key(key)?.1 == FLAT_CHANGES_TAG {
                let changes = decode_flat_changes(value)?;
                accounts.extend(changes.accounts);
                for (account, slots) in changes.storage {
                    storage.entry(account).or_default().extend(slots);
                }
            }
            iterator.next();
        }
        Ok(())
    })?;
    let mut accounts: Vec<H256> = accounts.into_iter().collect();
    accounts.sort_unstable();
    let storage = storage
        .into_iter()
        .map(|(account, slots)| {
            let mut slots: Vec<H256> = slots.into_iter().collect();
            slots.sort_unstable();
            (account, slots)
        })
        .collect();
    Ok(ChangeSet { accounts, storage })
}

/// The pool rebuilds fan out on, apart from Rayon's global pool: a rebuild hashes and applies
/// up to hundreds of thousands of changes, and on the global pool it would hold the threads
/// block processing runs on. Half the machine's threads, from 4 to 8. `None` when its threads
/// could not be started; rebuilds then run on their caller's thread.
fn sparse_proof_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = (std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(8)
            / 2)
        .clamp(4, 8);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("archive-sparse-proof-{index}"))
            .build()
            .inspect_err(|error| {
                warn!("archive: sparse trie rebuilds run on their caller's thread: {error}")
            })
            .ok()
    })
    .as_ref()
}

/// The pool the reads of rebuilds fan out on: flat values and trie nodes, in chunks read at
/// once, so the disk has many reads in flight rather than the few a rebuild's own threads
/// would keep. As many threads as the machine has, from 8 to 16: they spend most of their time
/// waiting on the disk. Its threads also make the batched reads of the main database that a
/// thread outside every Rayon pool hands over (see `HistoryReader::read_live_many`). `None`
/// when its threads could not be started; reads then run on their caller's thread.
pub(crate) fn sparse_io_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(8)
            .clamp(8, 16);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("archive-sparse-io-{index}"))
            .build()
            .inspect_err(|error| {
                warn!("archive: sparse trie reads run on their caller's thread: {error}")
            })
            .ok()
    })
    .as_ref()
}

/// [`sparse_proof_pool`], when work over `items` items fans out on it: from `threshold` items
/// on, and only from a thread outside every Rayon pool. Rebuilds run inside a `OnceLock`
/// initialization, and a Rayon thread waiting on tasks, of its own pool or of another, runs
/// tasks of its own pool meanwhile: it could take one that waits on that same initialization,
/// and never return.
fn fan_out_pool(items: usize, threshold: usize) -> Option<&'static rayon::ThreadPool> {
    if items < threshold || rayon::current_thread_index().is_some() {
        return None;
    }
    sparse_proof_pool()
}

/// [`sparse_io_pool`], when reads of `items` items fan out on it: from `threshold` items on,
/// from a thread outside every Rayon pool or from one of [`sparse_proof_pool`]'s. A thread of
/// another pool waiting on the reads would run that pool's tasks meanwhile, which may wait on
/// what the thread holds (see [`fan_out_pool`]); the proof pool's tasks are parts of rebuilds,
/// none of which waits on anything another one holds.
pub(crate) fn io_fan_out_pool(
    items: usize,
    threshold: usize,
) -> Option<&'static rayon::ThreadPool> {
    if items < threshold {
        return None;
    }
    if rayon::current_thread_index().is_some()
        && !sparse_proof_pool().is_some_and(|pool| pool.current_thread_index().is_some())
    {
        return None;
    }
    sparse_io_pool()
}

/// The keys of `keys` (sorted) whose values in `cf` changed between `reader`'s block and block
/// `checkpoint`, each encoded to its flat key by `flat_key`, with their values as of
/// `reader`'s block (see [`HistoryReader::lookup_changed_between`]): in order, read in tasks
/// of [`KEYS_PER_READ_TASK`] keys on [`sparse_io_pool`] when [`io_fan_out_pool`] allows, else
/// on this thread.
fn read_changed<K: Copy + Send + Sync>(
    reader: &HistoryReader,
    cf: HistoryCf,
    checkpoint: BlockNumber,
    keys: &[K],
    flat_key: impl Fn(&K) -> Vec<u8> + Sync,
) -> Result<KeysAndValues<K>, StoreError> {
    let read = |chunk: &[K]| -> Result<Vec<KeyAndValue<K>>, StoreError> {
        reader
            .lookup_changed_between(cf, checkpoint, chunk, &flat_key)?
            .into_iter()
            .map(|(position, value)| -> Result<KeyAndValue<K>, StoreError> {
                let key = chunk.get(position).ok_or_else(|| {
                    StoreError::Custom(format!(
                        "a read of {} keys of {cf:?} named key {position}",
                        chunk.len()
                    ))
                })?;
                Ok((*key, value))
            })
            .collect()
    };
    let changed: Vec<KeyAndValue<K>> =
        match io_fan_out_pool(keys.len(), KEYS_PER_READ_TASK.saturating_mul(2)) {
            Some(pool) => pool
                .install(|| {
                    keys.par_chunks(KEYS_PER_READ_TASK)
                        .map(read)
                        .collect::<Result<Vec<_>, StoreError>>()
                })?
                .into_iter()
                .flatten()
                .collect(),
            None => read(keys)?,
        };
    Ok(changed.into_iter().unzip())
}

/// The accounts of `accounts` (hashed addresses, sorted) whose flat values changed between
/// `reader`'s block and block `checkpoint`, with their values as of `reader`'s block, in order
/// (see [`read_changed`]).
fn read_changed_accounts(
    reader: &HistoryReader,
    checkpoint: BlockNumber,
    accounts: &[H256],
) -> Result<KeysAndValues<H256>, StoreError> {
    read_changed(
        reader,
        HistoryCf::AccountFlat,
        checkpoint,
        accounts,
        |account| account_leaf_key(*account),
    )
}

/// The slots of `slots` (hashed keys, sorted) of the account whose hashed address is
/// `hashed_address` whose flat values changed between `reader`'s block and block
/// `checkpoint`, with their values as of `reader`'s block, in order (see [`read_changed`]).
fn read_changed_slots(
    reader: &HistoryReader,
    checkpoint: BlockNumber,
    hashed_address: H256,
    slots: &[H256],
) -> Result<KeysAndValues<H256>, StoreError> {
    read_changed(reader, HistoryCf::StorageFlat, checkpoint, slots, |slot| {
        hashed_storage_leaf_key(hashed_address, *slot)
    })
}

/// The state root of `reader`'s block: the pre-state root of the first archived block above
/// it, or the disk's root when no block above it up to the disk edge is archived.
fn state_root_of(reader: &HistoryReader) -> Result<H256, StoreError> {
    match RocksDbArchiveStore::first_header_above(
        &reader.archive,
        reader.target_block,
        reader.disk_edge_block,
    )? {
        Some(header) => Ok(header.parent_state_root),
        None => live_state_root(reader.live_snapshot.as_ref()),
    }
}

/// The storage root of the account whose hashed address is `hashed_address`, as of
/// `reader`'s block: the empty root when the account did not exist.
fn storage_root_of(reader: &HistoryReader, hashed_address: H256) -> Result<H256, StoreError> {
    match reader
        .lookup(HistoryCf::AccountFlat, &account_leaf_key(hashed_address))?
        .filter(|encoded| !encoded.is_empty())
    {
        Some(encoded) => Ok(AccountState::decode(&encoded)?.storage_root),
        None => Ok(EMPTY_TRIE_HASH),
    }
}

fn trie_error(message: String) -> TrieError {
    TrieError::DbError(StoreError::Custom(message).into())
}

/// Applies `values` (a value, or `None` for a removal, per key of `keys`, sorted) to `trie`
/// and returns its new root and the nodes the changes produced.
fn replay(
    mut trie: Trie,
    keys: &[H256],
    values: &[Option<Vec<u8>>],
) -> Result<RebuiltTrie, StoreError> {
    prefetch(&mut trie, keys)?;
    apply_changes(&mut trie, keys, values)?;
    Ok(trie.collect_changes_since_last_hash(&NativeCrypto))
}

/// Reads the nodes of `trie` that changing `keys` (sorted) walks, level by level, each level
/// in one batch of its database (see [`Trie::prefetch_sorted`]), from [`PREFETCH_MIN_KEYS`]
/// keys on. Only a cache: the changes walk the same nodes either way, and fetch any it left
/// out themselves.
fn prefetch(trie: &mut Trie, keys: &[H256]) -> Result<(), StoreError> {
    if keys.len() < PREFETCH_MIN_KEYS {
        return Ok(());
    }
    let paths: Vec<Nibbles> = keys
        .iter()
        .map(|key| Nibbles::from_bytes(key.as_bytes()))
        .collect();
    trie.prefetch_sorted(&paths)?;
    Ok(())
}

/// Applies `values` to `trie`: a value, or a removal for `None`, per key of `keys`.
fn apply_changes(
    trie: &mut Trie,
    keys: &[H256],
    values: &[Option<Vec<u8>>],
) -> Result<(), StoreError> {
    for (key, value) in keys.iter().zip(values) {
        match value {
            Some(value) => trie.insert(key.as_bytes().to_vec(), value.clone())?,
            None => {
                trie.remove(key.as_bytes())?;
            }
        }
    }
    Ok(())
}

/// The first nibble of a hashed address: the root branch child its account lives under.
fn first_nibble(hashed_address: &H256) -> u8 {
    hashed_address.0[0] >> 4
}

/// What one shard of [`rebuild_accounts_parallel`] produces: its nibble, its new child of the
/// root and the nodes under it; `None` when the shard's trie was not a branch at the root.
type ShardChild = Option<(u8, NodeRef, Vec<(Nibbles, Vec<u8>)>)>;

/// Rebuilds the account trie in parallel on the Rayon pool it runs in, one task per first
/// nibble of the changed accounts' hashed addresses, the way the block pipeline's merkleizer
/// shards it. Each task opens the checkpoint's trie, applies only its own accounts and commits
/// only its own child of the root, under path `[nibble]`, so every node lands at the path a
/// sequential rebuild gives it. The root is the checkpoint's with those children replaced.
/// `keys` must be sorted, with one value per key.
///
/// Returns the root and nodes, or `None` when the checkpoint's root is not a branch or the
/// result would not be one (a trie of a few accounts), which a sequential rebuild handles.
fn rebuild_accounts_parallel(
    at_checkpoint: &HistoryReader,
    checkpoint_root: H256,
    keys: &[H256],
    values: &[Option<Vec<u8>>],
) -> Result<Option<RebuiltTrie>, StoreError> {
    if keys.len() != values.len() {
        return Ok(None);
    }
    let Some(encoded_root) =
        ArchiveTrieDB::new(at_checkpoint.clone(), None).get(Nibbles::default())?
    else {
        return Ok(None);
    };
    let Node::Branch(mut root) = Node::decode(&encoded_root)? else {
        return Ok(None);
    };
    // Sorted keys: the accounts of one nibble are one run.
    type AccountRun<'a> = (u8, &'a [H256], &'a [Option<Vec<u8>>]);
    let mut shards: Vec<AccountRun<'_>> = Vec::with_capacity(16);
    let mut start = 0;
    while let Some(first) = keys.get(start) {
        let nibble = first_nibble(first);
        let run = keys
            .get(start..)
            .unwrap_or_default()
            .partition_point(|key| first_nibble(key) == nibble);
        let end = start.saturating_add(run.max(1));
        let (Some(shard_keys), Some(shard_values)) = (keys.get(start..end), values.get(start..end))
        else {
            return Ok(None);
        };
        shards.push((nibble, shard_keys, shard_values));
        start = end;
    }
    let children = shards
        .into_par_iter()
        .map(|(nibble, keys, values)| -> Result<ShardChild, StoreError> {
            let mut trie = Trie::open(
                Box::new(ArchiveTrieDB::new(at_checkpoint.clone(), None)),
                checkpoint_root,
            );
            prefetch(&mut trie, keys)?;
            apply_changes(&mut trie, keys, values)?;
            let Some(shard_root) = trie.root_node()? else {
                return Ok(None);
            };
            // Detached first, so the root is the only owner and commits without copies.
            trie.root = NodeRef::default();
            let Node::Branch(mut branch) = Arc::unwrap_or_clone(shard_root) else {
                return Ok(None);
            };
            let Some(slot) = branch.choices.get_mut(usize::from(nibble)) else {
                return Ok(None);
            };
            let mut child = std::mem::take(slot);
            let mut nodes = Vec::new();
            child.commit_sequential(Nibbles::from_hex(vec![nibble]), &mut nodes, &NativeCrypto);
            Ok(Some((nibble, child, nodes)))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let mut nodes = Vec::new();
    for child in children {
        let Some((nibble, child, shard_nodes)) = child else {
            return Ok(None);
        };
        let Some(slot) = root.choices.get_mut(usize::from(nibble)) else {
            return Ok(None);
        };
        *slot = child;
        nodes.extend(shard_nodes);
    }
    if root.choices.iter().filter(|child| child.is_valid()).count() < 2 {
        return Ok(None);
    }
    let mut root = NodeRef::from(Node::Branch(root));
    let hash = root
        .commit_sequential(Nibbles::default(), &mut nodes, &NativeCrypto)
        .finalize(&NativeCrypto);
    Ok(Some((hash, nodes)))
}

/// An account trie rebuilt at a block: the changes it was rebuilt from (which storage tries
/// are rebuilt from too) and the nodes they produced.
pub(crate) struct AccountOverlay {
    changes: ChangeSet,
    nodes: Nodes,
    /// Storage tries rebuilt to compute an account's uncomputed storage root (see
    /// [`UNCOMPUTED_STORAGE_ROOT`]), by hashed address: their nodes, which the rebuilt
    /// account trie's root vouches for.
    storage: SeededHashMap<H256, Arc<Nodes>>,
    /// Approximate heap bytes, for the cache's bound.
    bytes: usize,
}

impl AccountOverlay {
    fn new(
        changes: ChangeSet,
        nodes: Vec<(Nibbles, Vec<u8>)>,
        storage: SeededHashMap<H256, Arc<Nodes>>,
    ) -> Self {
        let mut bytes = changes.accounts.len().saturating_mul(32);
        for slots in changes.storage.values() {
            bytes = bytes.saturating_add(slots.len().saturating_add(1).saturating_mul(32));
        }
        let mut map = Nodes::with_capacity_and_hasher(nodes.len(), Default::default());
        for (path, node) in nodes {
            bytes = bytes.saturating_add(path.len() + node.len() + NODE_OVERHEAD);
            map.insert(path, node);
        }
        for nodes in storage.values() {
            for (path, node) in nodes.iter() {
                bytes = bytes.saturating_add(path.len() + node.len() + NODE_OVERHEAD);
            }
        }
        Self {
            changes,
            nodes: map,
            storage,
            bytes,
        }
    }
}

/// Whether `encoded` is an account whose storage root was never computed (see
/// [`UNCOMPUTED_STORAGE_ROOT`]).
fn has_uncomputed_storage_root(encoded: &[u8]) -> bool {
    AccountState::decode(encoded).is_ok_and(|state| state.storage_root == UNCOMPUTED_STORAGE_ROOT)
}

/// Identifies a rebuilt account trie by the state root it was rebuilt to and the root of the
/// checkpoint it was rebuilt from. Both tries are fixed by their roots, so an overlay found
/// under its key is right for any pair of blocks with those roots, on any chain.
type OverlayKey = (H256, H256);

/// The account tries a sparse archive rebuilt lately, least recently used first, bounded by
/// [`MAX_SPARSE_OVERLAY_CACHE`] entries and [`MAX_SPARSE_OVERLAY_CACHE_BYTES`] bytes, and the
/// rebuilds under way.
#[derive(Default)]
pub(crate) struct OverlayCache {
    entries: Mutex<VecDeque<(OverlayKey, Arc<AccountOverlay>)>>,
    /// Rebuilds under way, by the trie they rebuild (see [`Self::get_or_build`]).
    in_flight: Mutex<SeededHashMap<OverlayKey, Arc<InFlight>>>,
}

/// A rebuild of an account trie under way, which other reads of that trie wait on rather than
/// rebuild it again.
#[derive(Default)]
struct InFlight {
    /// How the rebuild ended, once it has: the trie, or why there is none.
    outcome: Mutex<Option<Result<Arc<AccountOverlay>, String>>>,
    ended: Condvar,
}

impl InFlight {
    /// Ends the rebuild with `outcome`, unless it ended already, and wakes every read waiting
    /// on it.
    fn end(&self, outcome: Result<Arc<AccountOverlay>, String>) {
        let mut slot = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(outcome);
        }
        drop(slot);
        self.ended.notify_all();
    }

    /// How the rebuild ended, waiting for it to end first.
    fn wait(&self) -> Result<Arc<AccountOverlay>, String> {
        let mut slot = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(outcome) = slot.as_ref() {
                return outcome.clone();
            }
            slot = self
                .ended
                .wait(slot)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Ends the rebuild `in_flight` of the trie under `key` when dropped, as a failure unless it
/// ended already, and takes it out of `cache`'s rebuilds under way: a rebuild that panics
/// never leaves reads waiting on it.
struct InFlightGuard<'a> {
    cache: &'a OverlayCache,
    key: OverlayKey,
    in_flight: Arc<InFlight>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.in_flight.end(Err(format!(
            "the rebuild of the account trie with root {:?} did not finish",
            self.key.0
        )));
        let mut in_flight = self
            .cache
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if in_flight
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.in_flight))
        {
            in_flight.remove(&self.key);
        }
    }
}

impl OverlayCache {
    /// The account trie under `key`: the kept one, else the one a rebuild under way gives once
    /// it ends, else the one `build` gives, kept for later reads. Reads of one trie at once
    /// rebuild it once: the first rebuilds it, the others wait on that rebuild and share how
    /// it ends, a failure included. A failure is not kept, and a rebuild that panics ends as a
    /// failure, so the next read rebuilds the trie anew and none waits forever.
    fn get_or_build(
        &self,
        key: OverlayKey,
        build: impl FnOnce() -> Result<Arc<AccountOverlay>, StoreError>,
    ) -> Result<Arc<AccountOverlay>, StoreError> {
        let in_flight = {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Under the lock: a rebuild keeps its trie before it leaves the rebuilds under
            // way, so a read finds one or the other.
            if let Some(overlay) = self.get(&key) {
                metrics::record_sparse_overlay_hit();
                return Ok(overlay);
            }
            let under_way = in_flight.get(&key).cloned();
            if let Some(under_way) = under_way {
                drop(in_flight);
                let overlay = under_way.wait().map_err(StoreError::Custom)?;
                metrics::record_sparse_overlay_hit();
                return Ok(overlay);
            }
            let started = Arc::new(InFlight::default());
            in_flight.insert(key, started.clone());
            started
        };
        let guard = InFlightGuard {
            cache: self,
            key,
            in_flight,
        };
        let outcome = build();
        if let Ok(overlay) = &outcome {
            self.insert(key, overlay.clone());
        }
        guard.in_flight.end(match &outcome {
            Ok(overlay) => Ok(overlay.clone()),
            Err(error) => Err(error.to_string()),
        });
        drop(guard);
        outcome
    }

    fn get(&self, key: &OverlayKey) -> Option<Arc<AccountOverlay>> {
        let mut entries = self.entries.lock().ok()?;
        let position = entries.iter().position(|(entry_key, _)| entry_key == key)?;
        let entry = entries.remove(position)?;
        let overlay = entry.1.clone();
        entries.push_back(entry);
        Some(overlay)
    }

    fn insert(&self, key: OverlayKey, overlay: Arc<AccountOverlay>) {
        if overlay.bytes > MAX_SPARSE_OVERLAY_CACHE_BYTES {
            return;
        }
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        entries.retain(|(entry_key, _)| *entry_key != key);
        entries.push_back((key, overlay));
        let mut total: usize = entries.iter().map(|(_, overlay)| overlay.bytes).sum();
        while entries.len() > MAX_SPARSE_OVERLAY_CACHE || total > MAX_SPARSE_OVERLAY_CACHE_BYTES {
            let Some((_, evicted)) = entries.pop_front() else {
                break;
            };
            total = total.saturating_sub(evicted.bytes);
        }
    }

    /// Drops every kept trie.
    pub(crate) fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

/// The tries of one block of a sparse archive that is not a checkpoint, rebuilt on first use
/// and shared by every trie opened through one view.
pub(crate) struct SparseTries {
    /// Reads as of the block.
    at_block: HistoryReader,
    /// Reads as of the checkpoint the tries are rebuilt from.
    at_checkpoint: HistoryReader,
    /// The block's state root, which the rebuilt account trie must have.
    state_root: H256,
    cache: Arc<OverlayCache>,
    account: OnceLock<Result<Arc<AccountOverlay>, String>>,
    /// The archive's flat-changes chunk (see [`crate::index::flat_changes_chunk_size`]).
    flat_changes_chunk: u64,
}

impl SparseTries {
    pub(crate) fn new(
        at_block: HistoryReader,
        checkpoint: BlockNumber,
        state_root: H256,
        cache: Arc<OverlayCache>,
        flat_changes_chunk: u64,
    ) -> Self {
        let mut at_checkpoint = at_block.clone();
        at_checkpoint.target_block = checkpoint;
        Self {
            at_block,
            at_checkpoint,
            state_root,
            cache,
            account: OnceLock::new(),
            flat_changes_chunk,
        }
    }

    /// The rebuilt account trie, built on the first call. A failure is kept and returned by
    /// every later call.
    fn account_overlay(&self) -> Result<Arc<AccountOverlay>, TrieError> {
        self.account
            .get_or_init(|| {
                self.load_account_overlay()
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(trie_error)
    }

    /// The storage trie of the account whose hashed address is `hashed_address`, rebuilt at
    /// the block from the checkpoint's: its root and nodes (see [`Self::rebuild_storage_from`]).
    /// Callers check the root.
    fn rebuild_storage(
        &self,
        hashed_address: H256,
        slots: &[H256],
    ) -> Result<RebuiltTrie, StoreError> {
        let root_at_checkpoint = storage_root_of(&self.at_checkpoint, hashed_address)?;
        self.rebuild_storage_from(hashed_address, root_at_checkpoint, slots)
    }

    /// The storage trie of the account whose hashed address is `hashed_address`, rebuilt at
    /// the block from the checkpoint's, whose root is `root_at_checkpoint`, with those of
    /// `slots` (sorted, a superset of the account's slots changed between the two) that
    /// changed set to their values at the block: its root and nodes. Without a changed slot,
    /// the checkpoint's root and no nodes. Callers check the root.
    fn rebuild_storage_from(
        &self,
        hashed_address: H256,
        root_at_checkpoint: H256,
        slots: &[H256],
    ) -> Result<RebuiltTrie, StoreError> {
        if root_at_checkpoint == UNCOMPUTED_STORAGE_ROOT {
            return Err(StoreError::Custom(format!(
                "the account {hashed_address:?} has no computed storage root at checkpoint {}",
                self.at_checkpoint.target_block
            )));
        }
        let (slots, values) = read_changed_slots(
            &self.at_block,
            self.at_checkpoint.target_block,
            hashed_address,
            slots,
        )?;
        if slots.is_empty() {
            return Ok((root_at_checkpoint, Vec::new()));
        }
        let trie = Trie::open(
            Box::new(ArchiveTrieDB::new(
                self.at_checkpoint.clone(),
                Some(hashed_address),
            )),
            root_at_checkpoint,
        );
        replay(trie, &slots, &values)
    }

    /// The account whose hashed address is `hashed_address` at the block, with its storage
    /// root computed when flat history holds none: the leaf of the rebuilt account trie. A
    /// leaf the rebuild left as it was holds the checkpoint's value, whose storage root is
    /// computed.
    pub(crate) fn exact_account_state(
        &self,
        hashed_address: H256,
    ) -> Result<Option<AccountState>, StoreError> {
        let overlay = self.account_overlay()?;
        let key = Nibbles::from_bytes(hashed_address.as_bytes());
        let encoded = match overlay.nodes.get(&key) {
            Some(encoded) => Some(encoded.clone()),
            None => self
                .at_checkpoint
                .lookup(HistoryCf::AccountFlat, &account_leaf_key(hashed_address))?,
        };
        encoded
            .filter(|encoded| !encoded.is_empty())
            .map(|encoded| AccountState::decode(&encoded).map_err(StoreError::from))
            .transpose()
    }

    fn load_account_overlay(&self) -> Result<Arc<AccountOverlay>, StoreError> {
        let checkpoint_root = state_root_of(&self.at_checkpoint)?;
        self.cache
            .get_or_build((self.state_root, checkpoint_root), || {
                self.build_account_overlay(checkpoint_root)
            })
    }

    /// The account trie rebuilt at the block from the checkpoint's, whose root is
    /// `checkpoint_root`, checked against the block's state root.
    fn build_account_overlay(
        &self,
        checkpoint_root: H256,
    ) -> Result<Arc<AccountOverlay>, StoreError> {
        let started = Instant::now();
        let block = self.at_block.target_block;
        let checkpoint = self.at_checkpoint.target_block;
        let mut changes = read_change_set(
            &self.at_block.archive,
            block.min(checkpoint),
            block.max(checkpoint),
            self.flat_changes_chunk,
        )?;
        // Only the accounts that changed between the two blocks: the records name every
        // account the chunks covering them changed, and the rest hold the same value at both.
        // An account whose storage root the block leaves uncomputed is among them, as the
        // checkpoint's value holds a computed one. The storage changes stay whole: each
        // storage rebuild sorts out its own slots the same way.
        let (accounts, mut values) =
            read_changed_accounts(&self.at_block, checkpoint, &changes.accounts)?;
        changes.accounts = accounts;
        // An account whose storage a window of blocks merkleized together changed holds no
        // storage root at the window's earlier blocks: its storage trie is rebuilt here and
        // its root put in the leaf. The account trie's root, checked below, vouches for it.
        let mut uncomputed = Vec::new();
        for (position, (account, value)) in changes.accounts.iter().zip(values.iter()).enumerate() {
            let Some(encoded) = value.as_deref() else {
                continue;
            };
            let state = AccountState::decode(encoded)?;
            if state.storage_root == UNCOMPUTED_STORAGE_ROOT {
                uncomputed.push((position, *account, state));
            }
        }
        // Several such tries are rebuilt in parallel when this thread may fan out (see
        // `fan_out_pool`); each reads its slots through one iterator of the archive.
        let rebuild = |(_, account, _): &(usize, H256, AccountState)| {
            let slots = changes
                .storage
                .get(account)
                .map(Vec::as_slice)
                .unwrap_or_default();
            self.rebuild_storage(*account, slots)
        };
        let rebuilt: Vec<RebuiltTrie> = match fan_out_pool(uncomputed.len(), 2) {
            Some(pool) => pool.install(|| {
                uncomputed
                    .par_iter()
                    .map(rebuild)
                    .collect::<Result<Vec<_>, StoreError>>()
            })?,
            None => uncomputed.iter().map(rebuild).collect::<Result<_, _>>()?,
        };
        let mut storage = SeededHashMap::default();
        for ((position, account, mut state), (root, nodes)) in uncomputed.into_iter().zip(rebuilt) {
            state.storage_root = root;
            let Some(value) = values.get_mut(position) else {
                return Err(StoreError::Custom(format!(
                    "no flat value read for the account {account:?}"
                )));
            };
            *value = Some(state.encode_to_vec());
            storage.insert(account, Arc::new(nodes.into_iter().collect::<Nodes>()));
        }
        // In parallel when it may; a result that is not the block's root (a reassembly the
        // sharding does not cover) falls back to the sequential rebuild, whose result decides.
        let parallel = match fan_out_pool(changes.accounts.len(), PARALLEL_REBUILD_THRESHOLD) {
            Some(pool) => pool
                .install(|| {
                    rebuild_accounts_parallel(
                        &self.at_checkpoint,
                        checkpoint_root,
                        &changes.accounts,
                        &values,
                    )
                })?
                .filter(|(root, _)| *root == self.state_root),
            None => None,
        };
        let (root, nodes) = match parallel {
            Some(rebuilt) => rebuilt,
            None => {
                let trie = Trie::open(
                    Box::new(ArchiveTrieDB::new(self.at_checkpoint.clone(), None)),
                    checkpoint_root,
                );
                replay(trie, &changes.accounts, &values)?
            }
        };
        if root != self.state_root {
            return Err(StoreError::Custom(format!(
                "the account trie of block {block} rebuilt from checkpoint {checkpoint} has \
                 root {root:?}, not the block's state root {:?}",
                self.state_root
            )));
        }
        let overlay = Arc::new(AccountOverlay::new(changes, nodes, storage));
        metrics::record_sparse_overlay_build(started.elapsed());
        Ok(overlay)
    }
}

/// The node at `key`: the rebuilt one when the rebuild produced it, else `fallback`'s.
fn overlay_or(
    nodes: &Nodes,
    key: Nibbles,
    fallback: &ArchiveTrieDB,
) -> Result<Option<Vec<u8>>, TrieError> {
    match nodes.get(&key) {
        Some(node) => Ok((!node.is_empty()).then(|| node.clone())),
        None => fallback.get(key),
    }
}

/// The account trie of a sparse archive's non-checkpoint block: leaves from flat history at
/// the block, nodes from the rebuild, and every other node as of the checkpoint.
pub(crate) struct SparseAccountTrieDB {
    tries: Arc<SparseTries>,
    at_block: ArchiveTrieDB,
    at_checkpoint: ArchiveTrieDB,
}

impl SparseAccountTrieDB {
    pub(crate) fn new(tries: Arc<SparseTries>) -> Self {
        Self {
            at_block: ArchiveTrieDB::new(tries.at_block.clone(), None),
            at_checkpoint: ArchiveTrieDB::new(tries.at_checkpoint.clone(), None),
            tries,
        }
    }
}

impl TrieDB for SparseAccountTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        if key.len() == LEAF_KEY_LEN {
            let value = self.at_block.get(key.clone())?;
            // A leaf with an uncomputed storage root reads as the rebuilt one; one the rebuild
            // left as it was, as the checkpoint's, whose storage root is computed.
            if value.as_deref().is_some_and(has_uncomputed_storage_root) {
                let overlay = self.tries.account_overlay()?;
                return match overlay.nodes.get(&key) {
                    Some(rebuilt) => Ok((!rebuilt.is_empty()).then(|| rebuilt.clone())),
                    None => self.at_checkpoint.get(key),
                };
            }
            return Ok(value);
        }
        let overlay = self.tries.account_overlay()?;
        overlay_or(&overlay.nodes, key, &self.at_checkpoint)
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        // Read-only, like every archived trie.
        self.at_block.put_batch(key_values)
    }

    /// Every account leaf has its flat value, read at the block (see [`ArchiveTrieDB`]).
    fn flatkeyvalue_computed(&self, _key: Nibbles) -> bool {
        true
    }

    fn supports_flatkeyvalue(&self) -> bool {
        true
    }
}

/// One storage trie of a sparse archive's non-checkpoint block, rebuilt like the account
/// trie when it differs from the checkpoint's. It walks its nodes, like every archived
/// storage trie (see [`ArchiveTrieDB`]).
pub(crate) struct SparseStorageTrieDB {
    tries: Arc<SparseTries>,
    hashed_address: H256,
    at_block: ArchiveTrieDB,
    at_checkpoint: ArchiveTrieDB,
    /// The rebuilt nodes, built on first use; `None` when the trie is the same at the block
    /// as at the checkpoint, or empty at the block.
    nodes: OnceLock<Result<Option<Arc<Nodes>>, String>>,
}

impl SparseStorageTrieDB {
    pub(crate) fn new(tries: Arc<SparseTries>, hashed_address: H256) -> Self {
        Self {
            at_block: ArchiveTrieDB::new(tries.at_block.clone(), Some(hashed_address)),
            at_checkpoint: ArchiveTrieDB::new(tries.at_checkpoint.clone(), Some(hashed_address)),
            tries,
            hashed_address,
            nodes: OnceLock::new(),
        }
    }

    fn load(&self) -> Result<Option<Arc<Nodes>>, StoreError> {
        let tries = &self.tries;
        let root_at_block = storage_root_of(&tries.at_block, self.hashed_address)?;
        if root_at_block == UNCOMPUTED_STORAGE_ROOT {
            // Rebuilt with the account trie, which computed the root and checked it.
            let overlay = tries.account_overlay()?;
            return match overlay.storage.get(&self.hashed_address) {
                Some(nodes) => Ok(Some(nodes.clone())),
                None => Err(StoreError::Custom(format!(
                    "the account {:?} has no computed storage root at block {}",
                    self.hashed_address, tries.at_block.target_block
                ))),
            };
        }
        let root_at_checkpoint = storage_root_of(&tries.at_checkpoint, self.hashed_address)?;
        if root_at_block == EMPTY_TRIE_HASH || root_at_block == root_at_checkpoint {
            return Ok(None);
        }
        let overlay = tries.account_overlay()?;
        let slots = overlay
            .changes
            .storage
            .get(&self.hashed_address)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let hashed_address = self.hashed_address;
        let (root, nodes) =
            tries.rebuild_storage_from(hashed_address, root_at_checkpoint, slots)?;
        if root != root_at_block {
            return Err(StoreError::Custom(format!(
                "the storage trie of account {hashed_address:?} at block {} rebuilt from \
                 checkpoint {} has root {root:?}, not the account's storage root \
                 {root_at_block:?}",
                tries.at_block.target_block, tries.at_checkpoint.target_block
            )));
        }
        Ok(Some(Arc::new(nodes.into_iter().collect())))
    }
}

impl TrieDB for SparseStorageTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        if key.len() == LEAF_KEY_LEN {
            return self.at_block.get(key);
        }
        let nodes = self
            .nodes
            .get_or_init(|| self.load().map_err(|error| error.to_string()))
            .clone()
            .map_err(trie_error)?;
        match nodes {
            Some(nodes) => overlay_or(&nodes, key, &self.at_checkpoint),
            None => self.at_checkpoint.get(key),
        }
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        self.at_block.put_batch(key_values)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;
    use crate::{
        keys::HistorySchema,
        lookup::tests::{KeyHistory, archive_reader},
    };

    /// Rebuilds SHALL fan out on a pool of their own, of 4 to 8 threads named for it, and
    /// only for enough items and from a thread outside every Rayon pool: never from one of
    /// its threads, nor from one of another pool, either of which could run a task waiting
    /// on the caller's own initialization while it waits. Their reads SHALL fan out on a pool
    /// of 8 to 16 threads named for it, from outside every Rayon pool and from the rebuilds'
    /// own threads, and never from a thread of another pool or of the reading pool itself.
    #[test]
    fn rebuilds_fan_out_on_their_own_pool_only_from_outside_rayon() {
        let pool = sparse_proof_pool().expect("the pool starts");
        assert!((4..=8).contains(&pool.current_num_threads()));
        let name = pool.install(|| std::thread::current().name().map(str::to_owned));
        assert!(name.is_some_and(|name| name.starts_with("archive-sparse-proof-")));
        assert!(fan_out_pool(10, 10).is_some());
        assert!(fan_out_pool(9, 10).is_none());
        assert!(pool.install(|| fan_out_pool(10, 10)).is_none());
        assert!(rayon::scope(|_| fan_out_pool(10, 10)).is_none());

        let io_pool = sparse_io_pool().expect("the reading pool starts");
        assert!((8..=16).contains(&io_pool.current_num_threads()));
        let name = io_pool.install(|| std::thread::current().name().map(str::to_owned));
        assert!(name.is_some_and(|name| name.starts_with("archive-sparse-io-")));
        assert!(io_fan_out_pool(10, 10).is_some());
        assert!(io_fan_out_pool(9, 10).is_none());
        assert!(pool.install(|| io_fan_out_pool(10, 10)).is_some());
        assert!(io_pool.install(|| io_fan_out_pool(10, 10)).is_none());
        assert!(rayon::scope(|_| io_fan_out_pool(10, 10)).is_none());
    }

    /// Changed accounts read in chunks on the reading pool SHALL be, in order, exactly the
    /// accounts with a change between the block and the checkpoint, each with what a read of
    /// it as of the block gives, as one batch reads them: below the checkpoint and above it,
    /// also when the read starts on a thread of the rebuilds' pool, as a rebuild's does, or
    /// of the reading pool, which reads on that thread alone.
    #[test]
    fn changed_account_reads_fanned_out_in_chunks_match_one_batch() {
        let accounts: Vec<H256> = (1..=KEYS_PER_READ_TASK as u64 * 2 + 37)
            .map(H256::from_low_u64_be)
            .collect();
        // Every third account changed at block 2 and every fifth other one created there,
        // every fourth one changed at block 3; the main database holds all but every seventh.
        let mut history: Vec<(Vec<u8>, KeyHistory)> = Vec::new();
        let mut live: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (index, account) in accounts.iter().enumerate() {
            let key = account_leaf_key(*account);
            let byte = index as u8;
            let mut changes: KeyHistory = Vec::new();
            if index % 3 == 0 {
                changes.push((2, Some(vec![0xa0, byte])));
            } else if index % 5 == 0 {
                changes.push((2, None));
            }
            if index % 4 == 0 {
                changes.push((3, Some(vec![0xc0, byte])));
            }
            if !changes.is_empty() {
                history.push((key.clone(), changes));
            }
            if index % 7 != 0 {
                live.push((key, vec![0xb0, byte]));
            }
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let (_store, reader) = archive_reader(
            &dir,
            HistorySchema::V2,
            HistoryCf::AccountFlat,
            3,
            &history,
            &live,
        );
        let changed_at_2 = |index: usize| index % 3 == 0 || index % 5 == 0;
        // Below the checkpoint and above it: blocks 1 and 2, 2 and 1.
        for (block, checkpoint) in [(1, 2), (2, 1)] {
            let reader = HistoryReader {
                target_block: block,
                ..reader.clone()
            };
            let (expected_accounts, expected_values): (Vec<H256>, Vec<Option<Vec<u8>>>) = accounts
                .iter()
                .enumerate()
                .filter(|(index, _)| changed_at_2(*index))
                .map(|(_, account)| {
                    let value = reader
                        .lookup(HistoryCf::AccountFlat, &account_leaf_key(*account))
                        .expect("read an account")
                        .filter(|value| !value.is_empty());
                    (*account, value)
                })
                .unzip();
            let context = format!("block {block} checkpoint {checkpoint}");
            assert!(
                expected_values.iter().any(Option::is_some)
                    && expected_values.iter().any(Option::is_none),
                "{context}"
            );
            assert!(expected_accounts.len() < accounts.len(), "{context}");
            let expected = (expected_accounts, expected_values);

            assert!(io_fan_out_pool(accounts.len(), KEYS_PER_READ_TASK * 2).is_some());
            assert_eq!(
                read_changed_accounts(&reader, checkpoint, &accounts)
                    .expect("read in chunks on the pool"),
                expected,
                "{context}"
            );
            let one_batch: (Vec<H256>, Vec<Option<Vec<u8>>>) = reader
                .lookup_changed_between(HistoryCf::AccountFlat, checkpoint, &accounts, |account| {
                    account_leaf_key(*account)
                })
                .expect("read in one batch")
                .into_iter()
                .map(|(position, value)| (accounts[position], value))
                .unzip();
            assert_eq!(one_batch, expected, "{context}");
            let pool = sparse_proof_pool().expect("the pool starts");
            assert_eq!(
                pool.install(|| read_changed_accounts(&reader, checkpoint, &accounts))
                    .expect("read from a thread of the rebuilds' pool"),
                expected,
                "{context}"
            );
            let io_pool = sparse_io_pool().expect("the reading pool starts");
            assert_eq!(
                io_pool
                    .install(|| read_changed_accounts(&reader, checkpoint, &accounts))
                    .expect("read on a thread of the reading pool"),
                expected,
                "{context}"
            );
        }
    }

    /// An empty rebuilt account trie.
    fn empty_overlay() -> Arc<AccountOverlay> {
        Arc::new(AccountOverlay::new(
            ChangeSet::default(),
            Vec::new(),
            SeededHashMap::default(),
        ))
    }

    /// Reads waiting on the rebuild of the trie under `key`: every share of it but the
    /// cache's and its rebuild's.
    fn waiting_on(cache: &OverlayCache, key: &OverlayKey) -> usize {
        cache
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .map_or(0, |in_flight| {
                Arc::strong_count(in_flight).saturating_sub(2)
            })
    }

    /// Runs `build` once another read waits on it, or fails after a while.
    fn hold_until_waited_on(
        cache: &OverlayCache,
        key: &OverlayKey,
        build: impl FnOnce() -> Result<Arc<AccountOverlay>, StoreError>,
    ) -> Result<Arc<AccountOverlay>, StoreError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while waiting_on(cache, key) == 0 {
            assert!(
                Instant::now() < deadline,
                "no other read waited on the rebuild"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        build()
    }

    /// Two reads of one account trie at once SHALL rebuild it once and both get that trie,
    /// which the cache then keeps, with no rebuild left under way.
    #[test]
    fn concurrent_reads_of_one_trie_rebuild_it_once() {
        let cache = OverlayCache::default();
        let key = (H256::repeat_byte(0x01), H256::repeat_byte(0x02));
        let builds = AtomicUsize::new(0);
        let read = || {
            cache.get_or_build(key, || {
                hold_until_waited_on(&cache, &key, || {
                    builds.fetch_add(1, Ordering::SeqCst);
                    Ok(empty_overlay())
                })
            })
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(read);
            let second = scope.spawn(read);
            (
                first.join().expect("the first read"),
                second.join().expect("the second read"),
            )
        });
        let (first, second) = (
            first.expect("the first read's trie"),
            second.expect("the second read's trie"),
        );
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            cache
                .get(&key)
                .is_some_and(|kept| Arc::ptr_eq(&kept, &first))
        );
        assert!(
            cache
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    /// A rebuild that panics SHALL fail the read waiting on it rather than leave it waiting,
    /// keep nothing, and leave no rebuild under way, so the next read rebuilds the trie.
    #[test]
    fn a_rebuild_that_panics_fails_its_waiters_and_is_retried() {
        let cache = OverlayCache::default();
        let key = (H256::repeat_byte(0x03), H256::repeat_byte(0x04));
        let builds = AtomicUsize::new(0);
        let read = || {
            cache.get_or_build(key, || {
                hold_until_waited_on(&cache, &key, || {
                    builds.fetch_add(1, Ordering::SeqCst);
                    panic!("a rebuild panics");
                })
            })
        };
        let outcomes = std::thread::scope(|scope| {
            let first = scope.spawn(read);
            let second = scope.spawn(read);
            [first.join(), second.join()]
        });
        // One read rebuilt the trie and panicked; the other one waited on it and failed.
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_err()).count(),
            1
        );
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, Ok(Err(StoreError::Custom(_)))))
        );
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(cache.get(&key).is_none());
        assert_eq!(waiting_on(&cache, &key), 0);
        assert!(
            cache
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );

        let rebuilt = cache
            .get_or_build(key, || {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(empty_overlay())
            })
            .expect("the next read rebuilds the trie");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert!(
            cache
                .get(&key)
                .is_some_and(|kept| Arc::ptr_eq(&kept, &rebuilt))
        );
    }
}
