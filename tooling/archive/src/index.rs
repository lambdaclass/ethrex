//! The per-block index: what each archived block wrote, and where its state came from.
//!
//! The `block_reverse_index` column family holds up to three records per archived block, keyed
//! `block_number.to_be_bytes() || tag`:
//!
//! - tag [`HEADER_TAG`]: `block_hash || parent_state_root` (64 bytes). Small and read on every
//!   historical open, to check a requested state root (see `RocksDbArchiveStore`).
//! - tag [`CHANGES_TAG`]: the history entries the block wrote, as `varint(count)` followed by
//!   `cf_id || varint(key_len) || on_disk_key` per entry. The history key is the on-disk key
//!   with the block number appended (see [`crate::keys`]), so it is not stored again. Read only
//!   to roll a block back, and dropped once the block can no longer be rolled back.
//! - tag [`FLAT_CHANGES_TAG`] (sparse archives only): the accounts and storage slots whose flat
//!   values the block changed, packed in the shorter of two layouts (see
//!   [`encode_flat_changes`]), or, at the last block a commit wrote of a chunk of
//!   [`flat_changes_chunk_size`] blocks, those of all its blocks of that chunk that no deep
//!   reorg can unwind. Once no rollback can reach a chunk any more, its records are merged into
//!   one, at the last of them. Never dropped. Absent when there is nothing to name.

use std::borrow::Cow;

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;

use crate::keys::{decode_varint, encode_varint};

/// Tag of a block's header record.
pub const HEADER_TAG: u8 = 0x00;
/// Tag of a block's changed-keys record.
pub const CHANGES_TAG: u8 = 0x01;
/// Tag of a block's changed-accounts-and-slots record, kept by sparse archives only and
/// never dropped: it names the accounts and storage slots whose flat values the block
/// changed, so a trie can be rebuilt at any block from a checkpoint (see `crate::sparse`).
pub const FLAT_CHANGES_TAG: u8 = 0x02;

/// Blocks whose flat changes one [`FLAT_CHANGES_TAG`] record may merge, for an archive whose
/// checkpoints are fewer than [`COARSE_FLAT_CHANGES_CHUNK_SIZE`] blocks apart (see
/// [`flat_changes_chunk_size`]): the blocks of a commit that no deep reorg can unwind share
/// one record per aligned chunk of this many blocks, keyed at the last of them in the commit.
/// A reader of a block range therefore also reads the records keyed up to the end of the chunk
/// holding its last block. Divides every power-of-two checkpoint stride from 64 up.
pub const FLAT_CHANGES_CHUNK_SIZE: u64 = 64;

/// Blocks whose flat changes one [`FLAT_CHANGES_TAG`] record may merge for an archive whose
/// checkpoints are at least this many blocks apart (see [`flat_changes_chunk_size`]): a hot
/// account or slot is then named once per chunk of this many blocks instead of once per
/// [`FLAT_CHANGES_CHUNK_SIZE`] blocks. Divides every power-of-two checkpoint stride from 512
/// up, and is a multiple of [`FLAT_CHANGES_CHUNK_SIZE`].
pub const COARSE_FLAT_CHANGES_CHUNK_SIZE: u64 = 512;

/// Blocks whose flat changes one [`FLAT_CHANGES_TAG`] record may merge for an archive whose
/// checkpoints are at least [`WIDE_TRIE_CHECKPOINT_STRIDE`] blocks apart (see
/// [`flat_changes_chunk_size`]): one chunk per checkpoint interval at that stride, so a hot
/// account or slot is named once per interval. A multiple of
/// [`COARSE_FLAT_CHANGES_CHUNK_SIZE`] and of the 2048 blocks archives at this stride used
/// before, whose records it therefore reads alike.
pub const WIDE_FLAT_CHANGES_CHUNK_SIZE: u64 = 4096;

/// The checkpoint stride from which an archive's flat changes go in
/// [`WIDE_FLAT_CHANGES_CHUNK_SIZE`]-block chunks.
pub const WIDE_TRIE_CHECKPOINT_STRIDE: u64 = 4096;

/// Blocks whose flat changes one [`FLAT_CHANGES_TAG`] record may merge for an archive whose
/// checkpoints are at least [`WIDEST_TRIE_CHECKPOINT_STRIDE`] blocks apart and fewer than
/// [`HALF_INTERVAL_TRIE_CHECKPOINT_STRIDE`] (see [`flat_changes_chunk_size`]): equal to
/// [`WIDE_FLAT_CHANGES_CHUNK_SIZE`].
pub const WIDEST_FLAT_CHANGES_CHUNK_SIZE: u64 = 4096;

/// A checkpoint stride from which an archive's flat changes go in
/// [`WIDEST_FLAT_CHANGES_CHUNK_SIZE`]-block chunks, up to
/// [`HALF_INTERVAL_TRIE_CHECKPOINT_STRIDE`].
pub const WIDEST_TRIE_CHECKPOINT_STRIDE: u64 = 8192;

/// The checkpoint stride from which an archive's flat changes go in chunks of half a
/// checkpoint interval, up to [`MAX_FLAT_CHANGES_CHUNK_SIZE`] (see [`flat_changes_chunk_size`]).
/// A block of an interval is rebuilt from the checkpoint before it up to the interval's middle,
/// the middle included, and from the one after it past there (see `crate::sparse`). With a
/// power-of-two stride, whose chunks end just before the middle: a block strictly before the
/// middle reads only the first half's records; the middle block, which starts the second half's
/// chunk, reads both halves'; and a block past the middle reads the second half's records and
/// those of the chunk the later checkpoint starts, which hold that checkpoint's own changes.
pub const HALF_INTERVAL_TRIE_CHECKPOINT_STRIDE: u64 = 16384;

/// Most blocks one [`FLAT_CHANGES_TAG`] record merges, whatever the checkpoint stride (see
/// [`flat_changes_chunk_size`]): a record names every account and slot its blocks changed, so
/// longer chunks would grow without bound with the chain's activity.
pub const MAX_FLAT_CHANGES_CHUNK_SIZE: u64 = 32768;

/// The chunk of blocks one [`FLAT_CHANGES_TAG`] record may merge in an archive whose
/// checkpoints are `trie_stride` blocks apart, which its writes and its reads use alike:
/// from [`HALF_INTERVAL_TRIE_CHECKPOINT_STRIDE`] up, the largest power of two at most half the
/// stride, up to [`MAX_FLAT_CHANGES_CHUNK_SIZE`] (8192 blocks from 16384, 16384 from 32768,
/// and 32768 from 65536 on); below it, [`WIDE_FLAT_CHANGES_CHUNK_SIZE`] from
/// [`WIDE_TRIE_CHECKPOINT_STRIDE`] up, [`COARSE_FLAT_CHANGES_CHUNK_SIZE`] from that many
/// blocks up, and [`FLAT_CHANGES_CHUNK_SIZE`] below.
///
/// Each chunk size is a power-of-two multiple of every smaller one, so an archive written with
/// smaller chunks reads as well with larger ones: a reader takes the records keyed up to the
/// end of the chunk holding the last block it needs, and a larger chunk, aligned to the
/// smaller one, ends at or after the end of the smaller chunk holding the same block. So the
/// records of smaller chunks below some block and of larger ones above it are all read where
/// needed, as are those of commits that each wrote part of one chunk: every commit writes its
/// own record for the blocks of a chunk it holds, keyed at the last of them, and a reader takes
/// all of them.
pub const fn flat_changes_chunk_size(trie_stride: u64) -> u64 {
    if trie_stride >= HALF_INTERVAL_TRIE_CHECKPOINT_STRIDE {
        // A power of two whatever the stride, so every smaller size divides it.
        let half = 1u64 << (trie_stride / 2).ilog2();
        if half < MAX_FLAT_CHANGES_CHUNK_SIZE {
            half
        } else {
            MAX_FLAT_CHANGES_CHUNK_SIZE
        }
    } else if trie_stride >= WIDE_TRIE_CHECKPOINT_STRIDE {
        WIDE_FLAT_CHANGES_CHUNK_SIZE
    } else if trie_stride >= COARSE_FLAT_CHANGES_CHUNK_SIZE {
        COARSE_FLAT_CHANGES_CHUNK_SIZE
    } else {
        FLAT_CHANGES_CHUNK_SIZE
    }
}

/// Most flat-changes chunks of at most [`WIDE_FLAT_CHANGES_CHUNK_SIZE`] blocks one commit merges
/// the records of (see [`flat_changes_chunks_coalesced_per_commit`]).
pub(crate) const MAX_FLAT_CHANGES_CHUNKS_COALESCED_PER_COMMIT: u64 = 4;

/// How many flat-changes chunks of `chunk_size` blocks one commit merges the records of (see
/// `RocksDbArchiveStore::stage_flat_changes_coalesce`): as many as fit in the blocks of
/// [`MAX_FLAT_CHANGES_CHUNKS_COALESCED_PER_COMMIT`] chunks of [`WIDE_FLAT_CHANGES_CHUNK_SIZE`]
/// blocks (16384), and one at least: four chunks of up to 4096 blocks, two of 8192 and one of
/// 16384, each 16384 blocks or fewer a commit, and one of 32768, the only size whose one chunk
/// takes twice that. An archive written before chunks were merged catches up over many commits,
/// each reading and merging a bounded number of blocks' records.
pub(crate) fn flat_changes_chunks_coalesced_per_commit(chunk_size: u64) -> u64 {
    let blocks = MAX_FLAT_CHANGES_CHUNKS_COALESCED_PER_COMMIT * WIDE_FLAT_CHANGES_CHUNK_SIZE;
    (blocks / chunk_size.max(1)).clamp(1, MAX_FLAT_CHANGES_CHUNKS_COALESCED_PER_COMMIT)
}

/// The column families an archived block writes history to, by their id in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryCf {
    AccountFlat = 0,
    StorageFlat = 1,
    AccountTrie = 2,
    StorageTrie = 3,
}

impl HistoryCf {
    pub fn from_id(id: u8) -> Result<Self, StoreError> {
        match id {
            0 => Ok(Self::AccountFlat),
            1 => Ok(Self::StorageFlat),
            2 => Ok(Self::AccountTrie),
            3 => Ok(Self::StorageTrie),
            other => Err(StoreError::Custom(format!(
                "archive index names unknown history column family {other}"
            ))),
        }
    }
}

/// Key of one of a block's index records.
pub fn index_key(block_number: BlockNumber, tag: u8) -> [u8; 9] {
    let mut key = [0u8; 9];
    key[..8].copy_from_slice(&block_number.to_be_bytes());
    key[8] = tag;
    key
}

/// Splits an index key into its block number and tag.
pub fn decode_index_key(key: &[u8]) -> Result<(BlockNumber, u8), StoreError> {
    let bytes = <[u8; 9]>::try_from(key)
        .map_err(|_| StoreError::Custom(format!("archive index key has length {}", key.len())))?;
    let mut number = [0u8; 8];
    number.copy_from_slice(&bytes[..8]);
    Ok((BlockNumber::from_be_bytes(number), bytes[8]))
}

/// A block's identity and pre-state root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockHeaderRecord {
    pub block_hash: H256,
    pub parent_state_root: H256,
}

impl BlockHeaderRecord {
    pub fn encode(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(self.block_hash.as_bytes());
        out[32..].copy_from_slice(self.parent_state_root.as_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != 64 {
            return Err(StoreError::Custom(format!(
                "archive block header record has length {}",
                bytes.len()
            )));
        }
        Ok(Self {
            block_hash: H256::from_slice(&bytes[..32]),
            parent_state_root: H256::from_slice(&bytes[32..]),
        })
    }
}

/// Encodes a block's changed keys.
pub fn encode_changes(changes: &[(HistoryCf, &[u8])]) -> Vec<u8> {
    let bytes: usize = changes.iter().map(|(_, key)| key.len() + 3).sum();
    let mut out = Vec::with_capacity(bytes + 10);
    encode_varint(&mut out, changes.len() as u64);
    for (cf, key) in changes {
        out.push(*cf as u8);
        encode_varint(&mut out, key.len() as u64);
        out.extend_from_slice(key);
    }
    out
}

/// Room left in front of a [`ChangesWriter`]'s entries for their count: the longest varint
/// of a `u64`.
const COUNT_ROOM: usize = 10;

/// Builds a block's changed-keys record, byte for byte what [`encode_changes`] returns, in
/// one buffer reused for every block of a commit. Entries are appended as the block's
/// history is staged; the count, known only once all are in, is written as a varint ending
/// where the entries start, in room left for it.
#[derive(Debug)]
pub struct ChangesWriter {
    buffer: Vec<u8>,
    count: u64,
}

impl Default for ChangesWriter {
    fn default() -> Self {
        Self {
            buffer: vec![0; COUNT_ROOM],
            count: 0,
        }
    }
}

impl ChangesWriter {
    /// Starts the next block's record, keeping the buffer's capacity.
    pub fn clear(&mut self) {
        self.buffer.truncate(COUNT_ROOM);
        self.count = 0;
    }

    /// Appends one changed key.
    pub fn push(&mut self, cf: HistoryCf, on_disk_key: &[u8]) {
        encode_change(&mut self.buffer, cf, on_disk_key);
        self.count = self.count.saturating_add(1);
    }

    /// Appends `count` changed keys, `entries` holding each as [`encode_change`] appends it.
    pub fn push_encoded(&mut self, count: u64, entries: &[u8]) {
        self.buffer.extend_from_slice(entries);
        self.count = self.count.saturating_add(count);
    }

    /// The record of the keys pushed since the last [`Self::clear`].
    pub fn finish(&mut self) -> &[u8] {
        let start = write_count(&mut self.buffer[..COUNT_ROOM], self.count);
        &self.buffer[start..]
    }
}

/// Appends changed key `on_disk_key` of `cf` to `buffer`, as one entry of a changed-keys
/// record.
pub fn encode_change(buffer: &mut Vec<u8>, cf: HistoryCf, on_disk_key: &[u8]) {
    buffer.push(cf as u8);
    encode_varint(buffer, on_disk_key.len() as u64);
    buffer.extend_from_slice(on_disk_key);
}

/// Writes `count` as an unsigned LEB128 varint (the bytes [`encode_varint`] appends) at the
/// end of `room`, and returns where it starts.
fn write_count(room: &mut [u8], count: u64) -> usize {
    let significant_bits = (u64::BITS - count.leading_zeros()) as usize;
    let len = significant_bits.div_ceil(7).max(1);
    let start = room.len().saturating_sub(len);
    let mut value = count;
    for byte in &mut room[start..] {
        *byte = (value as u8 & 0x7f) | 0x80;
        value >>= 7;
    }
    if let Some(last) = room.last_mut() {
        *last &= 0x7f;
    }
    start
}

/// The accounts and storage slots a block changed, by hashed address and hashed slot: a
/// [`FLAT_CHANGES_TAG`] record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlatChanges {
    /// Hashed addresses of the accounts the block changed.
    pub accounts: Vec<H256>,
    /// Per hashed address, the hashed slots of its storage the block changed.
    pub storage: Vec<(H256, Vec<H256>)>,
}

/// Bytes a [`FLAT_CHANGES_TAG`] record in a versioned layout starts with: ten varint
/// continuation bytes. No record in the legacy layout starts with them: its first item, the
/// account count, is a `u64` varint of at most ten bytes, the tenth below `0x02` (see
/// `crate::keys::decode_varint`).
pub(crate) const VERSIONED_FLAT_CHANGES_ESCAPE: [u8; 10] = [0xFF; 10];

/// Version of the compact layout of a [`FLAT_CHANGES_TAG`] record (see
/// [`encode_flat_changes`]).
const COMPACT_FLAT_CHANGES_VERSION: u8 = 0x01;

/// Bytes of a hashed address or slot.
const HASH_LEN: usize = 32;

/// Prefix widths a hash list may take, each with the least count of hashes it is tried at (see
/// [`encode_flat_changes`]). A width's bucket counts take a byte at least for each value of its
/// prefix, and it saves a byte per hash over the next narrower width: below 257 hashes width 1
/// never makes a list shorter than width 0, and below 65,536 width 2 saves at most a few hundred
/// bytes over width 1.
const BUCKETED_WIDTHS: [(usize, usize); 2] = [(1, 257), (2, 65_536)];

/// Bytes a storage account of a compact record takes at least when the accounts hold it: its
/// reference and its slot count, a byte each.
const MIN_REFERENCED_STORAGE_ACCOUNT_LEN: usize = 2;

/// Bytes a storage account of a compact record takes at least when the accounts do not hold
/// it: the zero reference, its hashed address and its slot count.
const MIN_LITERAL_STORAGE_ACCOUNT_LEN: usize = 1 + HASH_LEN + 1;

/// Most storage accounts the decoder of a compact record makes room for before it reads any:
/// a corrupt record claiming many cannot make it reserve far more memory than it holds.
const MAX_PRESIZED_STORAGE_ACCOUNTS: usize = 1024;

/// Encodes `changes` in the shorter of two layouts, the legacy one when they tie:
///
/// - legacy: `varint(accounts) || accounts × 32 bytes || varint(storage accounts) || per
///   account: 32 bytes || varint(slots) || slots × 32 bytes`;
/// - compact, version 1:
///
/// ```text
/// [0xFF; 10]          escape (see VERSIONED_FLAT_CHANGES_ESCAPE)
/// 0x01                version
/// accounts            hash list of the hashed addresses
/// varint(storage accounts)
/// per storage account, in order of its hashed address:
///     varint(0) || 32 bytes    its hashed address, when the accounts do not hold it
///     varint(index + 1)        when it is the accounts' `index`th
///     slots                    hash list of its hashed slots
/// ```
///
/// A hash list holds sorted, distinct hashes as `varint(count)`, then, unless the count is
/// zero, a prefix width `w` of 0, 1 or 2 and: for 0, every hash whole; for 1 or 2, how many of
/// the hashes start with each of the 256 or 65,536 values of their first `w` bytes, in order,
/// as varints, then the last `32 - w` bytes of every hash. Each list takes the width that makes
/// it shortest, the narrowest of any that tie; width 1 only from 257 hashes on, width 2 only
/// from 65,536.
///
/// Readers take a record as the set of accounts and slots it names. The compact layout names
/// them in order and once each, so a record whose accounts or slots are out of order or
/// repeated is encoded from sorted copies without repeats, and one naming a storage account
/// twice keeps the legacy layout.
pub fn encode_flat_changes(changes: &FlatChanges) -> Vec<u8> {
    let legacy_len = legacy_flat_changes_len(changes);
    if let Some(ordered) = ordered_flat_changes(changes) {
        let plan = compact_flat_changes_plan(&ordered);
        if plan.len < legacy_len {
            return encode_compact_flat_changes(&ordered, &plan);
        }
    }
    encode_legacy_flat_changes(changes)
}

/// Encodes `changes` in the legacy layout (see [`encode_flat_changes`]).
pub(crate) fn encode_legacy_flat_changes(changes: &FlatChanges) -> Vec<u8> {
    let mut out = Vec::with_capacity(legacy_flat_changes_len(changes));
    encode_varint(&mut out, changes.accounts.len() as u64);
    for account in &changes.accounts {
        out.extend_from_slice(account.as_bytes());
    }
    encode_varint(&mut out, changes.storage.len() as u64);
    for (account, slots) in &changes.storage {
        out.extend_from_slice(account.as_bytes());
        encode_varint(&mut out, slots.len() as u64);
        for slot in slots {
            out.extend_from_slice(slot.as_bytes());
        }
    }
    out
}

/// Bytes the unsigned LEB128 varint of `value` takes.
fn varint_len(value: u64) -> usize {
    ((u64::BITS - value.leading_zeros()) as usize)
        .div_ceil(7)
        .max(1)
}

/// Bytes [`encode_legacy_flat_changes`] gives `changes`.
fn legacy_flat_changes_len(changes: &FlatChanges) -> usize {
    let storage: usize = changes
        .storage
        .iter()
        .map(|(_, slots)| HASH_LEN + varint_len(slots.len() as u64) + HASH_LEN * slots.len())
        .sum();
    varint_len(changes.accounts.len() as u64)
        + HASH_LEN * changes.accounts.len()
        + varint_len(changes.storage.len() as u64)
        + storage
}

/// `changes` with its accounts, its storage accounts and each one's slots sorted and without
/// repeats, borrowed when they already are; `None` when it names a storage account twice.
fn ordered_flat_changes(changes: &FlatChanges) -> Option<Cow<'_, FlatChanges>> {
    let strictly_sorted = |hashes: &[H256]| hashes.windows(2).all(|pair| pair[0] < pair[1]);
    if strictly_sorted(&changes.accounts)
        && changes.storage.windows(2).all(|pair| pair[0].0 < pair[1].0)
        && changes
            .storage
            .iter()
            .all(|(_, slots)| strictly_sorted(slots))
    {
        return Some(Cow::Borrowed(changes));
    }
    let sorted = |hashes: &[H256]| {
        let mut hashes = hashes.to_vec();
        hashes.sort_unstable();
        hashes.dedup();
        hashes
    };
    let mut storage: Vec<(H256, Vec<H256>)> = changes
        .storage
        .iter()
        .map(|(account, slots)| (*account, sorted(slots)))
        .collect();
    storage.sort_unstable_by_key(|(account, _)| *account);
    if storage.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    Some(Cow::Owned(FlatChanges {
        accounts: sorted(&changes.accounts),
        storage,
    }))
}

/// The bucket a hash falls in at prefix width `width`: the value of its first `width` bytes,
/// big-endian.
fn bucket_of(hash: &H256, width: usize) -> usize {
    hash.as_bytes()
        .iter()
        .take(width)
        .fold(0, |bucket, byte| bucket << 8 | usize::from(*byte))
}

/// Bytes of the bucket counts of `hashes`, sorted, at prefix width `width`: a varint per
/// bucket, one byte for each empty one.
fn bucket_counts_len(hashes: &[H256], width: usize) -> usize {
    let mut filled = 0usize;
    let mut len = 0usize;
    for run in hashes.chunk_by(|a, b| bucket_of(a, width) == bucket_of(b, width)) {
        filled += 1;
        len += varint_len(run.len() as u64);
    }
    len + (1usize << (8 * width)).saturating_sub(filled)
}

/// Bytes of the hash list of `hashes`, sorted, distinct and not empty, at prefix width
/// `width`.
fn hash_list_len_at(hashes: &[H256], width: usize) -> usize {
    let count = hashes.len();
    let buckets = if width == 0 {
        0
    } else {
        bucket_counts_len(hashes, width)
    };
    varint_len(count as u64) + 1 + buckets + (HASH_LEN - width) * count
}

/// How the compact layout writes a hash list: at which prefix width, in how many bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HashListPlan {
    width: usize,
    len: usize,
}

/// The prefix width that makes the hash list of `hashes`, sorted and distinct, shortest, the
/// narrowest of any that tie, and the list's length at that width.
fn hash_list_plan(hashes: &[H256]) -> HashListPlan {
    let count = hashes.len();
    if count == 0 {
        return HashListPlan {
            width: 0,
            len: varint_len(0),
        };
    }
    let mut best = HashListPlan {
        width: 0,
        len: hash_list_len_at(hashes, 0),
    };
    for (width, least) in BUCKETED_WIDTHS {
        if count < least {
            break;
        }
        let len = hash_list_len_at(hashes, width);
        if len < best.len {
            best = HashListPlan { width, len };
        }
    }
    best
}

/// Appends the hash list of `hashes`, sorted and distinct, at prefix width `width`, the one
/// [`hash_list_plan`] picks for them.
fn write_hash_list(out: &mut Vec<u8>, hashes: &[H256], width: usize) {
    encode_varint(out, hashes.len() as u64);
    if hashes.is_empty() {
        return;
    }
    out.push(width as u8);
    if width > 0 {
        let mut runs = hashes
            .chunk_by(|a, b| bucket_of(a, width) == bucket_of(b, width))
            .peekable();
        for bucket in 0..1usize << (8 * width) {
            let in_bucket = runs
                .next_if(|run| {
                    run.first()
                        .is_some_and(|hash| bucket_of(hash, width) == bucket)
                })
                .map_or(0, <[H256]>::len);
            encode_varint(out, in_bucket as u64);
        }
    }
    for hash in hashes {
        out.extend_from_slice(hash.as_bytes().get(width..).unwrap_or_default());
    }
}

/// How the compact layout names storage account `account` given the sorted `accounts`: its
/// position among them, plus one, or zero then its hashed address.
fn account_reference(accounts: &[H256], account: &H256) -> Option<u64> {
    accounts
        .binary_search(account)
        .ok()
        .map(|index| index as u64 + 1)
}

/// How the compact layout writes a record: worked out once, both to size the record and to
/// write it.
#[derive(Debug)]
struct CompactFlatChangesPlan {
    /// How the accounts' hash list is written.
    accounts: HashListPlan,
    /// Per storage account, in order: its reference (see [`account_reference`]) and how its
    /// slots' hash list is written.
    storage: Vec<(Option<u64>, HashListPlan)>,
    /// Bytes of the whole record.
    len: usize,
}

/// How the compact layout writes `changes`, already sorted and without repeats.
fn compact_flat_changes_plan(changes: &FlatChanges) -> CompactFlatChangesPlan {
    let accounts = hash_list_plan(&changes.accounts);
    let storage: Vec<(Option<u64>, HashListPlan)> = changes
        .storage
        .iter()
        .map(|(account, slots)| {
            (
                account_reference(&changes.accounts, account),
                hash_list_plan(slots),
            )
        })
        .collect();
    let storage_len: usize = storage
        .iter()
        .map(|(reference, slots)| reference.map_or(1 + HASH_LEN, varint_len) + slots.len)
        .sum();
    let len = VERSIONED_FLAT_CHANGES_ESCAPE.len()
        + 1
        + accounts.len
        + varint_len(changes.storage.len() as u64)
        + storage_len;
    CompactFlatChangesPlan {
        accounts,
        storage,
        len,
    }
}

/// Encodes `changes`, already sorted and without repeats, in the compact layout as `plan`, its
/// [`compact_flat_changes_plan`], says.
fn encode_compact_flat_changes(changes: &FlatChanges, plan: &CompactFlatChangesPlan) -> Vec<u8> {
    let mut out = Vec::with_capacity(plan.len);
    out.extend_from_slice(&VERSIONED_FLAT_CHANGES_ESCAPE);
    out.push(COMPACT_FLAT_CHANGES_VERSION);
    write_hash_list(&mut out, &changes.accounts, plan.accounts.width);
    encode_varint(&mut out, changes.storage.len() as u64);
    for ((account, slots), (reference, slots_plan)) in changes.storage.iter().zip(&plan.storage) {
        match reference {
            Some(reference) => encode_varint(&mut out, *reference),
            None => {
                encode_varint(&mut out, 0);
                out.extend_from_slice(account.as_bytes());
            }
        }
        write_hash_list(&mut out, slots, slots_plan.width);
    }
    out
}

/// Decodes what [`encode_flat_changes`] wrote, in either layout, refusing a record that is cut
/// short or runs past its end. A compact record is also refused when its version is unknown,
/// a hash list's width is not 0, 1 or 2, its bucket counts do not add up to its count or its
/// hashes are not sorted and distinct, a storage account names a position past the accounts,
/// or the storage accounts are not in order.
pub fn decode_flat_changes(bytes: &[u8]) -> Result<FlatChanges, StoreError> {
    match bytes.strip_prefix(&VERSIONED_FLAT_CHANGES_ESCAPE) {
        Some(versioned) => decode_versioned_flat_changes(versioned),
        None => decode_legacy_flat_changes(bytes),
    }
}

fn malformed_flat_changes(what: impl std::fmt::Display) -> StoreError {
    StoreError::Custom(format!("archive flat changes record {what}"))
}

/// Takes 32 bytes off the front of `bytes` as a hash.
fn take_hash(bytes: &mut &[u8]) -> Result<H256, StoreError> {
    let (hash, rest) = bytes
        .split_at_checked(HASH_LEN)
        .ok_or_else(|| malformed_flat_changes("is truncated"))?;
    *bytes = rest;
    Ok(H256::from_slice(hash))
}

/// Decodes a record in the legacy layout (see [`encode_flat_changes`]).
fn decode_legacy_flat_changes(mut bytes: &[u8]) -> Result<FlatChanges, StoreError> {
    fn take_count(bytes: &mut &[u8]) -> Result<usize, StoreError> {
        let count = decode_varint(bytes)?;
        // Every counted item takes at least 32 bytes.
        usize::try_from(count)
            .ok()
            .filter(|count| count.saturating_mul(32) <= bytes.len())
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "archive flat changes record claims {count} items in {} bytes",
                    bytes.len()
                ))
            })
    }
    let account_count = take_count(&mut bytes)?;
    let mut accounts = Vec::with_capacity(account_count);
    for _ in 0..account_count {
        accounts.push(take_hash(&mut bytes)?);
    }
    let storage_count = take_count(&mut bytes)?;
    let mut storage = Vec::with_capacity(storage_count);
    for _ in 0..storage_count {
        let account = take_hash(&mut bytes)?;
        let slot_count = take_count(&mut bytes)?;
        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            slots.push(take_hash(&mut bytes)?);
        }
        storage.push((account, slots));
    }
    if !bytes.is_empty() {
        return Err(StoreError::Custom(format!(
            "archive flat changes record has {} trailing bytes",
            bytes.len()
        )));
    }
    Ok(FlatChanges { accounts, storage })
}

/// Decodes a record in a versioned layout, `bytes` being what follows its escape.
fn decode_versioned_flat_changes(bytes: &[u8]) -> Result<FlatChanges, StoreError> {
    let Some((&version, mut bytes)) = bytes.split_first() else {
        return Err(malformed_flat_changes("has no version"));
    };
    if version != COMPACT_FLAT_CHANGES_VERSION {
        return Err(malformed_flat_changes(format_args!(
            "has unknown version {version}"
        )));
    }
    let accounts = take_hash_list(&mut bytes)?;
    let storage_count = decode_varint(&mut bytes)?;
    // Storage accounts are distinct, so at most one per account is named by its position;
    // every other one holds its hashed address.
    let storage_count = usize::try_from(storage_count)
        .ok()
        .filter(|count| {
            let referenced = (*count).min(accounts.len());
            let literal = count - referenced;
            referenced
                .checked_mul(MIN_REFERENCED_STORAGE_ACCOUNT_LEN)
                .zip(literal.checked_mul(MIN_LITERAL_STORAGE_ACCOUNT_LEN))
                .and_then(|(referenced, literal)| referenced.checked_add(literal))
                .is_some_and(|least| least <= bytes.len())
        })
        .ok_or_else(|| {
            malformed_flat_changes(format_args!(
                "claims {storage_count} storage accounts in {} bytes",
                bytes.len()
            ))
        })?;
    let mut storage: Vec<(H256, Vec<H256>)> =
        Vec::with_capacity(storage_count.min(MAX_PRESIZED_STORAGE_ACCOUNTS));
    for _ in 0..storage_count {
        let reference = decode_varint(&mut bytes)?;
        let account = match reference.checked_sub(1) {
            None => take_hash(&mut bytes)?,
            Some(index) => usize::try_from(index)
                .ok()
                .and_then(|index| accounts.get(index))
                .copied()
                .ok_or_else(|| {
                    malformed_flat_changes(format_args!(
                        "names account {index} of {}",
                        accounts.len()
                    ))
                })?,
        };
        if storage
            .last()
            .is_some_and(|(previous, _)| *previous >= account)
        {
            return Err(malformed_flat_changes(
                "holds storage accounts out of order",
            ));
        }
        let slots = take_hash_list(&mut bytes)?;
        storage.push((account, slots));
    }
    if !bytes.is_empty() {
        return Err(malformed_flat_changes(format_args!(
            "has {} trailing bytes",
            bytes.len()
        )));
    }
    Ok(FlatChanges { accounts, storage })
}

/// Takes a hash list (see [`encode_flat_changes`]) off the front of `bytes`.
fn take_hash_list(bytes: &mut &[u8]) -> Result<Vec<H256>, StoreError> {
    let count = decode_varint(bytes)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let Some((&width, rest)) = bytes.split_first() else {
        return Err(malformed_flat_changes("is truncated"));
    };
    let width = usize::from(width);
    if width != 0
        && !BUCKETED_WIDTHS
            .iter()
            .any(|(bucketed, _)| *bucketed == width)
    {
        return Err(malformed_flat_changes(format_args!(
            "has a hash list of prefix width {width}"
        )));
    }
    let suffix_len = HASH_LEN - width;
    // Every hash takes its suffix at least.
    let count = usize::try_from(count)
        .ok()
        .filter(|count| {
            count
                .checked_mul(suffix_len)
                .is_some_and(|len| len <= rest.len())
        })
        .ok_or_else(|| {
            malformed_flat_changes(format_args!(
                "claims {count} hashes in {} bytes",
                rest.len()
            ))
        })?;
    let (counts, rest) = if width == 0 {
        (&[][..], rest)
    } else {
        // The bucket counts, read once here to check they add up to the count and to find
        // where the suffixes start, and again below as the hashes are rebuilt.
        let mut after_counts = rest;
        let mut total = 0usize;
        for _ in 0..1usize << (8 * width) {
            let in_bucket = decode_varint(&mut after_counts)?;
            total = usize::try_from(in_bucket)
                .ok()
                .and_then(|in_bucket| total.checked_add(in_bucket))
                .filter(|total| *total <= count)
                .ok_or_else(|| malformed_flat_changes("has bucket counts past its count"))?;
        }
        if total != count {
            return Err(malformed_flat_changes(format_args!(
                "has bucket counts adding up to {total}, not {count}"
            )));
        }
        rest.split_at(rest.len() - after_counts.len())
    };
    let (suffixes, rest) = rest
        .split_at_checked(count * suffix_len)
        .ok_or_else(|| malformed_flat_changes("is truncated"))?;
    let mut suffixes = suffixes.chunks_exact(suffix_len);
    let mut hashes = Vec::with_capacity(count);
    let mut push = |prefix: &[u8], suffixes: &mut std::slice::ChunksExact<'_, u8>| {
        let suffix = suffixes
            .next()
            .ok_or_else(|| malformed_flat_changes("is truncated"))?;
        let mut hash = [0u8; HASH_LEN];
        let (head, tail) = hash.split_at_mut(prefix.len());
        head.copy_from_slice(prefix);
        tail.copy_from_slice(suffix);
        hashes.push(H256(hash));
        Ok::<(), StoreError>(())
    };
    if width == 0 {
        for _ in 0..count {
            push(&[], &mut suffixes)?;
        }
    } else {
        let mut counts = counts;
        for bucket in 0..1usize << (8 * width) {
            let prefix = (bucket as u16).to_be_bytes();
            let prefix = prefix.get(prefix.len() - width..).unwrap_or_default();
            for _ in 0..decode_varint(&mut counts)? {
                push(prefix, &mut suffixes)?;
            }
        }
    }
    if hashes.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(malformed_flat_changes(
            "has a hash list out of order or repeating a hash",
        ));
    }
    *bytes = rest;
    Ok(hashes)
}

/// Decodes a block's changed keys without copying them: each item borrows its key from
/// `bytes`.
pub fn decode_changes(mut bytes: &[u8]) -> Result<Changes<'_>, StoreError> {
    let count = decode_varint(&mut bytes)?;
    // Each entry takes at least two bytes; a count that cannot fit is corruption.
    if count > (bytes.len() / 2) as u64 {
        return Err(StoreError::Custom(format!(
            "archive index claims {count} changes in {} bytes",
            bytes.len()
        )));
    }
    Ok(Changes {
        bytes,
        remaining: count,
    })
}

/// Iterator over a block's changed keys (see [`decode_changes`]). Yields an error, then
/// stops, on a malformed record.
pub struct Changes<'a> {
    bytes: &'a [u8],
    remaining: u64,
}

impl<'a> Changes<'a> {
    fn next_change(&mut self) -> Result<(HistoryCf, &'a [u8]), StoreError> {
        let Some((&cf, rest)) = self.bytes.split_first() else {
            return Err(StoreError::Custom("archive index is truncated".to_string()));
        };
        self.bytes = rest;
        let len = decode_varint(&mut self.bytes)?;
        let len = usize::try_from(len)
            .ok()
            .filter(|len| *len <= self.bytes.len())
            .ok_or_else(|| StoreError::Custom("archive index key overruns".to_string()))?;
        let (key, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok((HistoryCf::from_id(cf)?, key))
    }
}

impl<'a> Iterator for Changes<'a> {
    type Item = Result<(HistoryCf, &'a [u8]), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            if self.bytes.is_empty() {
                return None;
            }
            let trailing = self.bytes.len();
            self.bytes = &[];
            return Some(Err(StoreError::Custom(format!(
                "archive index has {trailing} trailing bytes"
            ))));
        }
        self.remaining -= 1;
        let change = self.next_change();
        if change.is_err() {
            self.remaining = 0;
            self.bytes = &[];
        }
        Some(change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The flat-changes chunk SHALL stay what it was below a 16384-block checkpoint stride (64
    /// blocks below 512, 512 from it, 4096 from 4096) and from there SHALL be half the
    /// interval, rounded down to a power of two, up to 32768 blocks: 8192 from 16384, 16384
    /// from 32768 and 32768 from 65536 on. Every size SHALL be a power-of-two multiple of each
    /// smaller one, so records written with smaller chunks read alike with larger ones.
    #[test]
    fn flat_changes_chunks_grow_to_half_an_interval_from_wide_strides() {
        let strides = [
            1, 64, 511, 512, 4095, 4096, 8192, 16383, 16384, 32767, 32768, 65535, 65536, 131072,
        ];
        let expected = [
            64, 64, 64, 512, 512, 4096, 4096, 4096, 8192, 8192, 16384, 16384, 32768, 32768,
        ];
        assert_eq!(strides.map(flat_changes_chunk_size), expected);
        assert_eq!(flat_changes_chunk_size(0), FLAT_CHANGES_CHUNK_SIZE);
        assert_eq!(
            flat_changes_chunk_size(u64::MAX),
            MAX_FLAT_CHANGES_CHUNK_SIZE
        );
        // Strides that are no power of two take the power of two at most half of them.
        assert_eq!(flat_changes_chunk_size(20_000), 8192);
        assert_eq!(flat_changes_chunk_size(40_000), 16384);
        assert_eq!(flat_changes_chunk_size(100_000), 32768);

        let tiers = [
            FLAT_CHANGES_CHUNK_SIZE,
            COARSE_FLAT_CHANGES_CHUNK_SIZE,
            WIDE_FLAT_CHANGES_CHUNK_SIZE,
            8192,
            16384,
            MAX_FLAT_CHANGES_CHUNK_SIZE,
        ];
        assert_eq!(WIDEST_FLAT_CHANGES_CHUNK_SIZE, WIDE_FLAT_CHANGES_CHUNK_SIZE);
        for size in tiers {
            assert!(size.is_power_of_two(), "{size}");
        }
        for pair in tiers.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
            assert_eq!(pair[1] % pair[0], 0, "{} divides {}", pair[0], pair[1]);
        }
        // Half an interval exactly, for the power-of-two strides of the half-interval tiers.
        for stride in [16384, 32768, 65536] {
            assert_eq!(flat_changes_chunk_size(stride), stride / 2);
        }
    }

    /// A commit SHALL merge four chunks of up to 4096 blocks, two of 8192 and one of 16384 or
    /// more, never none.
    #[test]
    fn longer_chunks_merge_fewer_per_commit() {
        for (chunk_size, chunks) in [
            (0, 4),
            (1, 4),
            (64, 4),
            (512, 4),
            (4096, 4),
            (8192, 2),
            (16384, 1),
            (32768, 1),
            (u64::MAX, 1),
        ] {
            assert_eq!(
                flat_changes_chunks_coalesced_per_commit(chunk_size),
                chunks,
                "{chunk_size}"
            );
        }
    }

    fn collect(bytes: &[u8]) -> Result<Vec<(HistoryCf, Vec<u8>)>, StoreError> {
        decode_changes(bytes)?
            .map(|change| change.map(|(cf, key)| (cf, key.to_vec())))
            .collect()
    }

    #[test]
    fn changes_round_trip() {
        let keys: Vec<Vec<u8>> = vec![vec![], vec![1, 2, 3], vec![0x11; 131]];
        let changes: Vec<(HistoryCf, &[u8])> = vec![
            (HistoryCf::AccountTrie, &keys[0]),
            (HistoryCf::StorageFlat, &keys[1]),
            (HistoryCf::StorageTrie, &keys[2]),
        ];
        let decoded = collect(&encode_changes(&changes)).expect("decode");
        let expected: Vec<(HistoryCf, Vec<u8>)> =
            changes.iter().map(|(cf, k)| (*cf, k.to_vec())).collect();
        assert_eq!(decoded, expected);
        assert!(collect(&[]).is_err());
        assert!(collect(&[0x05, 0x00]).is_err());
        let mut trailing = encode_changes(&changes);
        trailing.push(0x00);
        assert!(collect(&trailing).is_err());
    }

    /// One writer, reused across records whose counts sit on both sides of every varint
    /// length boundary a block can reach, with keys whose lengths do too.
    #[test]
    fn written_changes_match_the_encoded_ones() {
        let keys: Vec<Vec<u8>> = (0..=131usize)
            .map(|len| (0..len).map(|i| (i % 0x12) as u8).collect())
            .collect();
        let cfs = [
            HistoryCf::AccountFlat,
            HistoryCf::StorageFlat,
            HistoryCf::AccountTrie,
            HistoryCf::StorageTrie,
        ];
        let mut writer = ChangesWriter::default();
        for count in [0usize, 1, 127, 128, 16_383, 16_384, 3, 0] {
            let changes: Vec<(HistoryCf, &[u8])> = (0..count)
                .map(|i| (cfs[i % cfs.len()], keys[i % keys.len()].as_slice()))
                .collect();
            writer.clear();
            for (cf, key) in &changes {
                writer.push(*cf, key);
            }
            assert_eq!(
                writer.finish(),
                encode_changes(&changes).as_slice(),
                "{count} changes"
            );
            let decoded = collect(writer.finish()).expect("decode");
            assert_eq!(decoded.len(), count);
        }
    }

    #[test]
    fn written_count_matches_the_appended_varint() {
        let mut values: Vec<u64> = vec![0, 1, u64::MAX, u64::MAX - 1];
        for shift in (7..64).step_by(7) {
            let boundary = 1u64 << shift;
            values.extend([boundary - 1, boundary, boundary + 1]);
        }
        for value in values {
            let mut expected = Vec::new();
            encode_varint(&mut expected, value);
            let mut room = [0xEEu8; COUNT_ROOM];
            let start = write_count(&mut room, value);
            assert_eq!(&room[start..], expected.as_slice(), "{value}");
        }
    }

    #[test]
    fn flat_changes_round_trip() {
        for changes in [
            FlatChanges::default(),
            FlatChanges {
                accounts: vec![H256::repeat_byte(1), H256::repeat_byte(2)],
                storage: vec![
                    (H256::repeat_byte(3), vec![H256::repeat_byte(4)]),
                    (H256::repeat_byte(5), Vec::new()),
                    (
                        H256::repeat_byte(6),
                        (0..200u8).map(H256::repeat_byte).collect(),
                    ),
                ],
            },
        ] {
            let encoded = encode_flat_changes(&changes);
            assert_eq!(decode_flat_changes(&encoded).ok(), Some(changes.clone()));
            let mut trailing = encoded.clone();
            trailing.push(0);
            assert!(decode_flat_changes(&trailing).is_err());
            if !encoded.is_empty() {
                assert!(decode_flat_changes(&encoded[..encoded.len() - 1]).is_err());
            }
        }
    }

    /// A hash spread over every first byte, as hashed addresses and slots are: a deterministic
    /// stand-in for Keccak, SplitMix64 from `seed`.
    fn spread_hash(seed: u64) -> H256 {
        let mut state = seed;
        let mut bytes = [0u8; 32];
        for chunk in bytes.chunks_exact_mut(8) {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut mixed = state;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            mixed ^= mixed >> 31;
            chunk.copy_from_slice(&mixed.to_be_bytes());
        }
        H256(bytes)
    }

    /// `count` spread hashes of `salt`, sorted.
    fn sorted_hashes(count: usize, salt: u64) -> Vec<H256> {
        let mut hashes: Vec<H256> = (0..count as u64)
            .map(|i| spread_hash(salt << 40 | i))
            .collect();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), count);
        hashes
    }

    /// A record of `accounts` accounts, every `stride`th of which also has `slots` slots
    /// changed, and of `outside` storage accounts the accounts do not hold, with `slots` each.
    fn workload(accounts: usize, stride: usize, slots: usize, outside: usize) -> FlatChanges {
        let accounts = sorted_hashes(accounts, 1);
        let mut storage: Vec<(H256, Vec<H256>)> = accounts
            .iter()
            .step_by(stride.max(1))
            .chain(&sorted_hashes(outside, 2))
            .enumerate()
            .map(|(index, account)| (*account, sorted_hashes(slots, 1000 + index as u64)))
            .collect();
        storage.sort_unstable_by_key(|(account, _)| *account);
        FlatChanges { accounts, storage }
    }

    /// The prefix width of a compact record's account list, `None` for another record or an
    /// empty list.
    fn account_list_width(encoded: &[u8]) -> Option<u8> {
        let mut rest = encoded
            .strip_prefix(&VERSIONED_FLAT_CHANGES_ESCAPE)?
            .strip_prefix(&[COMPACT_FLAT_CHANGES_VERSION])?;
        let count = decode_varint(&mut rest).ok()?;
        if count == 0 {
            return None;
        }
        rest.first().copied()
    }

    /// Records whose account lists take every prefix width SHALL round-trip through the
    /// compact layout, at the length it plans, shorter than the legacy layout: none up to 256
    /// accounts, 1 from 257 and 2 well past 65,536, with storage accounts the accounts hold and
    /// ones they do not, and slot lists empty, short and bucketed.
    #[test]
    fn compact_flat_changes_round_trip_at_every_prefix_width() {
        for (accounts, width) in [
            (1, Some(0)),
            (256, Some(0)),
            (257, Some(1)),
            (5_000, Some(1)),
            (70_000, Some(2)),
        ] {
            let mut changes = workload(accounts, 7, 3, 2);
            // One storage account with no slots, one with enough to bucket them.
            changes.storage[0].1.clear();
            let last = changes.storage.len() - 1;
            changes.storage[last].1 = sorted_hashes(600, 77);
            let encoded = encode_flat_changes(&changes);
            assert!(
                encoded.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE),
                "{accounts}"
            );
            assert_eq!(account_list_width(&encoded), width, "{accounts}");
            assert_eq!(
                encoded.len(),
                compact_flat_changes_plan(&changes).len,
                "{accounts}"
            );
            assert!(
                encoded.len() < legacy_flat_changes_len(&changes),
                "{accounts}"
            );
            assert_eq!(
                decode_flat_changes(&encoded).ok(),
                Some(changes.clone()),
                "{accounts}"
            );
        }
        // No accounts at all, storage accounts only.
        let changes = FlatChanges {
            accounts: Vec::new(),
            storage: vec![(spread_hash(1), sorted_hashes(400, 3))],
        };
        let encoded = encode_flat_changes(&changes);
        assert_eq!(account_list_width(&encoded), None);
        assert_eq!(decode_flat_changes(&encoded).ok(), Some(changes));
    }

    /// `count` hashes, one for each of the first `count` values of a two-byte prefix: as evenly
    /// spread over the prefixes as hashes can be.
    fn hashes_one_per_two_byte_prefix(count: usize) -> Vec<H256> {
        (0..count)
            .map(|index| {
                let prefix = u16::try_from(index).expect("at most 65,536 hashes");
                let mut hash = spread_hash(index as u64).0;
                hash[..2].copy_from_slice(&prefix.to_be_bytes());
                H256(hash)
            })
            .collect()
    }

    /// A hash list SHALL take prefix width 2 from 65,536 hashes on, where 65,536 hashes spread
    /// evenly take 512 bytes less than at width 1 (each of width 1's 256 bucket counts takes two
    /// bytes, and width 2 saves a byte per hash for 65,536 bytes of counts), and not below; the
    /// record SHALL be written at the length planned and read back.
    #[test]
    fn hash_lists_take_width_2_from_65_536_hashes() {
        let even = hashes_one_per_two_byte_prefix(65_536);
        let plan = hash_list_plan(&even);
        assert_eq!(plan.width, 2);
        assert_eq!(plan.len, hash_list_len_at(&even, 2));
        assert_eq!(plan.len + 512, hash_list_len_at(&even, 1));

        let changes = FlatChanges {
            accounts: even,
            storage: Vec::new(),
        };
        let encoded = encode_flat_changes(&changes);
        assert_eq!(account_list_width(&encoded), Some(2));
        assert_eq!(encoded.len(), compact_flat_changes_plan(&changes).len);
        assert_eq!(decode_flat_changes(&encoded).ok(), Some(changes));

        let fewer = hashes_one_per_two_byte_prefix(65_535);
        assert_eq!(hash_list_plan(&fewer).width, 1);
    }

    /// Storage accounts SHALL be refused, before any room is made for them, when the bytes
    /// left could not hold them: a referenced one takes two bytes at least, and every one past
    /// the accounts' count holds its 32-byte hashed address, in 34 bytes at least. Records that
    /// fill the least room exactly SHALL decode.
    #[test]
    fn storage_accounts_no_bytes_could_hold_are_refused_at_their_count() {
        let claim_refused = |record: &[u8], count: u64| match decode_flat_changes(record) {
            Err(StoreError::Custom(message)) => {
                message.contains(&format!("claims {count} storage accounts"))
            }
            _ => false,
        };
        // Two bytes per claimed storage account, with no accounts and with three.
        for accounts in [Vec::new(), sorted_hashes(3, 7)] {
            for count in [40u64, 1 << 20, 1 << 40] {
                let room = usize::try_from(count.min(1 << 20) * 2).expect("small");
                let mut storage = Vec::new();
                encode_varint(&mut storage, count);
                storage.resize(storage.len() + room, 0);
                assert!(
                    claim_refused(&compact(&whole_list(&accounts), &storage), count),
                    "{} accounts, {count} storage accounts",
                    accounts.len()
                );
            }
        }

        // The least room exactly, then a byte less: referenced storage accounts and ones holding
        // their hashed address, interleaved, with no slots.
        for (referenced, literal) in [(0, 1), (0, 5), (3, 0), (3, 4), (100, 20)] {
            let accounts = sorted_hashes(referenced, 11);
            let mut owners: Vec<H256> = accounts
                .iter()
                .copied()
                .chain(sorted_hashes(literal, 12))
                .collect();
            owners.sort_unstable();
            let mut storage = Vec::new();
            encode_varint(&mut storage, owners.len() as u64);
            for owner in &owners {
                match accounts.binary_search(owner) {
                    Ok(index) => encode_varint(&mut storage, index as u64 + 1),
                    Err(_) => {
                        encode_varint(&mut storage, 0);
                        storage.extend_from_slice(owner.as_bytes());
                    }
                }
                encode_varint(&mut storage, 0);
            }
            let items = storage.len() - varint_len(owners.len() as u64);
            assert_eq!(items, 2 * referenced + 34 * literal);
            let record = compact(&whole_list(&accounts), &storage);
            assert_eq!(
                decode_flat_changes(&record).ok(),
                Some(FlatChanges {
                    accounts,
                    storage: owners.iter().map(|owner| (*owner, Vec::new())).collect(),
                }),
                "{referenced} referenced, {literal} literal"
            );
            assert!(
                claim_refused(&record[..record.len() - 1], owners.len() as u64),
                "{referenced} referenced, {literal} literal, a byte short"
            );
        }
    }

    /// A record SHALL take the compact layout only when it is shorter, and read back the same
    /// in either: an empty record and a lone account stay legacy, a storage account the
    /// accounts hold goes compact.
    #[test]
    fn records_take_the_shorter_layout() {
        let (account, slot) = (spread_hash(1), spread_hash(2));
        for (changes, compact) in [
            (FlatChanges::default(), false),
            (
                FlatChanges {
                    accounts: vec![account],
                    storage: Vec::new(),
                },
                false,
            ),
            (
                FlatChanges {
                    accounts: Vec::new(),
                    storage: vec![(account, vec![slot])],
                },
                false,
            ),
            (
                FlatChanges {
                    accounts: vec![account],
                    storage: vec![(account, vec![slot])],
                },
                true,
            ),
        ] {
            let encoded = encode_flat_changes(&changes);
            let legacy = encode_legacy_flat_changes(&changes);
            assert_eq!(
                encoded.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE),
                compact,
                "{changes:?}"
            );
            assert_eq!(
                encoded.len(),
                legacy.len().min(compact_flat_changes_plan(&changes).len)
            );
            if !compact {
                assert_eq!(encoded, legacy);
            }
            assert_eq!(decode_flat_changes(&encoded).ok(), Some(changes.clone()));
            assert_eq!(decode_flat_changes(&legacy).ok(), Some(changes));
        }
    }

    /// A record whose accounts and slots are out of order or repeated SHALL be encoded as the
    /// ordered set it names; one naming a storage account twice SHALL keep the legacy layout
    /// byte for byte.
    #[test]
    fn unordered_records_encode_as_the_sets_they_name() {
        let ordered = workload(40, 2, 4, 1);
        let mut unordered = ordered.clone();
        unordered.accounts.reverse();
        unordered.accounts.push(ordered.accounts[3]);
        unordered.storage.reverse();
        for (_, slots) in &mut unordered.storage {
            slots.reverse();
            if let Some(first) = slots.last().copied() {
                slots.push(first);
            }
        }
        let encoded = encode_flat_changes(&unordered);
        assert!(encoded.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE));
        assert_eq!(encoded, encode_flat_changes(&ordered));
        assert_eq!(decode_flat_changes(&encoded).ok(), Some(ordered.clone()));

        let mut repeated_owner = ordered.clone();
        repeated_owner.storage.push(ordered.storage[0].clone());
        let encoded = encode_flat_changes(&repeated_owner);
        assert_eq!(encoded, encode_legacy_flat_changes(&repeated_owner));
        assert_eq!(decode_flat_changes(&encoded).ok(), Some(repeated_owner));
    }

    /// No legacy record SHALL start with the escape: the legacy decoder refuses one that
    /// does, and no account count's varint starts with it.
    #[test]
    fn no_legacy_record_starts_with_the_escape() {
        let mut slice = &VERSIONED_FLAT_CHANGES_ESCAPE[..];
        assert!(decode_varint(&mut slice).is_err());
        let mut escaped = VERSIONED_FLAT_CHANGES_ESCAPE.to_vec();
        escaped.extend_from_slice(&[0x01, 0x00, 0x00]);
        assert!(decode_legacy_flat_changes(&escaped).is_err());
        for count in [0, 1, 127, 128, u64::MAX >> 1, u64::MAX] {
            let mut varint = Vec::new();
            encode_varint(&mut varint, count);
            assert!(
                !varint.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE),
                "{count}"
            );
        }
        assert_eq!(
            decode_flat_changes(&escaped).ok(),
            Some(FlatChanges::default())
        );
    }

    /// The compact layout of `accounts` (a hash list already encoded) and `storage` (the
    /// storage accounts, their count first, already encoded).
    fn compact(accounts: &[u8], storage: &[u8]) -> Vec<u8> {
        let mut record = VERSIONED_FLAT_CHANGES_ESCAPE.to_vec();
        record.push(COMPACT_FLAT_CHANGES_VERSION);
        record.extend_from_slice(accounts);
        record.extend_from_slice(storage);
        record
    }

    /// A hash list of prefix width 0 holding `hashes` as they come.
    fn whole_list(hashes: &[H256]) -> Vec<u8> {
        let mut list = Vec::new();
        encode_varint(&mut list, hashes.len() as u64);
        if !hashes.is_empty() {
            list.push(0);
        }
        for hash in hashes {
            list.extend_from_slice(hash.as_bytes());
        }
        list
    }

    /// A compact record SHALL be refused when cut short anywhere, when bytes follow it, with an
    /// unknown version, an unknown prefix width, bucket counts that do not add up, hashes out
    /// of order or repeated, a storage account named past the accounts or out of order, or
    /// counts no bytes could hold.
    #[test]
    fn malformed_compact_records_are_refused() {
        let valid = encode_flat_changes(&workload(300, 3, 2, 2));
        assert_eq!(account_list_width(&valid), Some(1));
        assert!(decode_flat_changes(&valid).is_ok());
        for length in VERSIONED_FLAT_CHANGES_ESCAPE.len()..valid.len() {
            assert!(
                decode_flat_changes(&valid[..length]).is_err(),
                "cut to {length} bytes"
            );
        }
        let mut trailing = valid.clone();
        trailing.push(0x00);

        let [low, high] = [spread_hash(5), spread_hash(6)];
        let (low, high) = (low.min(high), low.max(high));
        let mut refused = vec![trailing, VERSIONED_FLAT_CHANGES_ESCAPE.to_vec()];
        for version in [0x00, 0x02, 0xFF] {
            let mut record = compact(&whole_list(&[]), &[0]);
            record[VERSIONED_FLAT_CHANGES_ESCAPE.len()] = version;
            refused.push(record);
        }
        // Prefix width 3.
        let mut list = whole_list(&[low]);
        list[1] = 3;
        refused.push(compact(&list, &[0]));
        // Out of order, repeated.
        refused.push(compact(&whole_list(&[high, low]), &[0]));
        refused.push(compact(&whole_list(&[low, low]), &[0]));
        // Bucket counts adding up to one less and one more than the count.
        for skew in [-1i64, 1] {
            let mut list = Vec::new();
            encode_varint(&mut list, 1);
            list.push(1);
            for bucket in 0..256usize {
                let count = if bucket == usize::from(low.as_bytes()[0]) {
                    1 + skew
                } else {
                    0
                };
                encode_varint(&mut list, count.max(0) as u64);
            }
            list.extend_from_slice(&low.as_bytes()[1..]);
            refused.push(compact(&list, &[0]));
        }
        // A storage account past the accounts, then storage accounts out of order.
        let mut storage = Vec::new();
        encode_varint(&mut storage, 1);
        encode_varint(&mut storage, 3);
        storage.push(0);
        refused.push(compact(&whole_list(&[low, high]), &storage));
        let mut storage = Vec::new();
        encode_varint(&mut storage, 2);
        for reference in [2, 1] {
            encode_varint(&mut storage, reference);
            storage.push(0);
        }
        refused.push(compact(&whole_list(&[low, high]), &storage));
        let mut storage = Vec::new();
        encode_varint(&mut storage, 2);
        for _ in 0..2 {
            encode_varint(&mut storage, 0);
            storage.extend_from_slice(low.as_bytes());
            storage.push(0);
        }
        refused.push(compact(&whole_list(&[]), &storage));
        // Counts no bytes could hold.
        let mut list = Vec::new();
        encode_varint(&mut list, u64::MAX);
        list.push(0);
        refused.push(compact(&list, &[0]));
        let mut storage = Vec::new();
        encode_varint(&mut storage, u64::MAX);
        refused.push(compact(&whole_list(&[]), &storage));
        for record in refused {
            assert!(decode_flat_changes(&record).is_err(), "{record:?}");
        }
        // The storage-account references a valid record uses: by position and by hash.
        let mut storage = Vec::new();
        encode_varint(&mut storage, 2);
        encode_varint(&mut storage, 1);
        storage.push(0);
        encode_varint(&mut storage, 0);
        storage.extend_from_slice(high.as_bytes());
        storage.extend_from_slice(&whole_list(&[low]));
        assert_eq!(
            decode_flat_changes(&compact(&whole_list(&[low]), &storage)).ok(),
            Some(FlatChanges {
                accounts: vec![low],
                storage: vec![(low, Vec::new()), (high, vec![low])],
            })
        );
    }

    /// Sizes of each layout on synthetic records shaped like the chain's, every storage
    /// account among the accounts (a storage change changes the account's storage root): one
    /// block's (11.6% smaller compact), a chunk's (7.5%), a chunk with a hot contract whose
    /// slots take prefix width 1 (7.2%), and a wide chunk whose account list takes prefix
    /// width 2 (8.3%).
    #[test]
    fn flat_changes_sizes_on_synthetic_workloads() {
        let mut hot = workload(20_000, 5, 8, 0);
        hot.storage[0].1 = sorted_hashes(5_000, 99);
        for (name, changes, legacy, compact) in [
            ("block", workload(150, 4, 3, 0), 9_705, 8_583),
            ("chunk", workload(20_000, 5, 8, 0), 1_796_005, 1_660_970),
            ("hot contract", hot, 1_955_750, 1_815_971),
            (
                "wide chunk",
                workload(120_000, 8, 6, 0),
                7_215_005,
                6_618_489,
            ),
        ] {
            let encoded = encode_flat_changes(&changes);
            assert_eq!(
                (legacy_flat_changes_len(&changes), encoded.len()),
                (legacy, compact),
                "{name}"
            );
            assert_eq!(decode_flat_changes(&encoded).ok(), Some(changes), "{name}");
        }
    }

    proptest::proptest! {
        /// Any record SHALL read back as the ordered set it names, never longer than its
        /// legacy layout.
        #[test]
        fn any_record_reads_back_as_the_set_it_names(
            account_seeds in proptest::collection::vec(0u64..64, 0..40),
            storage in proptest::collection::vec(
                (0u64..80, proptest::collection::vec(0u64..64, 0..12)),
                0..12,
            ),
        ) {
            let changes = FlatChanges {
                accounts: account_seeds.iter().map(|seed| spread_hash(*seed)).collect(),
                storage: storage
                    .iter()
                    .map(|(owner, slots)| {
                        (spread_hash(*owner), slots.iter().map(|slot| spread_hash(1 << 32 | slot)).collect())
                    })
                    .collect(),
            };
            let encoded = encode_flat_changes(&changes);
            proptest::prop_assert!(encoded.len() <= legacy_flat_changes_len(&changes));
            let decoded = decode_flat_changes(&encoded).map_err(|error| {
                proptest::test_runner::TestCaseError::fail(error.to_string())
            })?;
            match ordered_flat_changes(&changes) {
                Some(ordered) if encoded.starts_with(&VERSIONED_FLAT_CHANGES_ESCAPE) => {
                    proptest::prop_assert_eq!(decoded, ordered.into_owned());
                }
                _ => proptest::prop_assert_eq!(decoded, changes),
            }
        }
    }

    #[test]
    fn index_keys_order_header_before_changes_and_by_block() {
        assert!(index_key(5, HEADER_TAG) < index_key(5, CHANGES_TAG));
        assert!(index_key(5, CHANGES_TAG) < index_key(6, HEADER_TAG));
        assert_eq!(
            decode_index_key(&index_key(u64::MAX, CHANGES_TAG)).ok(),
            Some((u64::MAX, CHANGES_TAG))
        );
    }
}
