//! Packed block bodies (`BODIES_V2`), packed receipts (`RECEIPTS_V3` / `RECEIPTS_V4`),
//! compact transaction locations (`TRANSACTION_LOCATIONS`), and pre-Merge full-sync replay
//! rows (`FULLSYNC_REPLAY`).

use std::sync::{Arc, Mutex, PoisonError};

use ethrex_common::{
    H256,
    types::{BlockHash, BlockNumber, Index, Receipt},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, error::RLPDecodeError};
use tracing::{debug, error, warn};

use crate::{
    api::{
        StorageBackend, StorageReadView, StorageWriteBatch,
        tables::{
            BLOCK_NUMBERS, BODIES, BODIES_V2, CANONICAL_BLOCK_HASHES, CHAIN_DATA, FULLSYNC_REPLAY,
            PACKED_CHUNK_BLOCKS, RECEIPTS_V2, RECEIPTS_V3, RECEIPTS_V4, STATE_HISTORY,
        },
    },
    archive_support::{read_disk_edge_block, read_disk_edge_block_hash},
    chain_history::{
        ChainHistoryRetention, RecordedChainHistory, ReplayPruneBounds, decode_replay_row,
        replay_discard_through, replay_key, replay_key_above, replay_key_number,
    },
    error::StoreError,
    rlp::BlockBodyRLP,
    store::{chain_data_key, decode_block_number, receipt_key, state_history_key_number},
    utils::ChainDataIndex,
};

/// First byte of a `TRANSACTION_LOCATIONS` value whose entries each fit a 32-bit block number
/// and a 16-bit index: `0x01 || (u32 BE block number || u16 BE index)*`, 6 bytes an entry.
/// Values written before this format are RLP lists, whose first byte is at least `0xc0`, so the
/// two never meet.
const TX_LOCATIONS_COMPACT: u8 = 0x01;
/// First byte of a value with an entry too wide for [`TX_LOCATIONS_COMPACT`]:
/// `0x02 || (u64 BE block number || u64 BE index)*`, 16 bytes an entry.
const TX_LOCATIONS_WIDE: u8 = 0x02;
const COMPACT_TX_LOCATION_LEN: usize = 6;
const WIDE_TX_LOCATION_LEN: usize = 16;

/// One location of a transaction as `TRANSACTION_LOCATIONS` holds it: the number of a block
/// that held it and its index there, and the block's hash in values written before locations
/// were stored without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoredTxLocation {
    pub block_number: BlockNumber,
    pub block_hash: Option<BlockHash>,
    pub index: Index,
}

/// Encodes a tx-location entry as the operand passed to `merge_cf`: one compact location (7
/// bytes; see [`TX_LOCATIONS_COMPACT`]).
pub(crate) fn encode_tx_location_operand(block_number: BlockNumber, index: Index) -> Vec<u8> {
    encode_compact_tx_locations(&[(block_number, index)])
}

/// Encodes `locations` without block hashes: in the compact format when every one fits it,
/// else in the wide one.
fn encode_compact_tx_locations(locations: &[(BlockNumber, Index)]) -> Vec<u8> {
    let narrow: Option<Vec<(u32, u16)>> = locations
        .iter()
        .map(|&(number, index)| Some((u32::try_from(number).ok()?, u16::try_from(index).ok()?)))
        .collect();
    match narrow {
        Some(narrow) => {
            let mut out = Vec::with_capacity(1 + narrow.len() * COMPACT_TX_LOCATION_LEN);
            out.push(TX_LOCATIONS_COMPACT);
            for (number, index) in narrow {
                out.extend_from_slice(&number.to_be_bytes());
                out.extend_from_slice(&index.to_be_bytes());
            }
            out
        }
        None => {
            let mut out = Vec::with_capacity(1 + locations.len() * WIDE_TX_LOCATION_LEN);
            out.push(TX_LOCATIONS_WIDE);
            for &(number, index) in locations {
                out.extend_from_slice(&number.to_be_bytes());
                out.extend_from_slice(&index.to_be_bytes());
            }
            out
        }
    }
}

/// Whether `bytes` is a value without block hashes (compact or wide), as opposed to an RLP list.
fn is_hashless_tx_locations(bytes: &[u8]) -> bool {
    matches!(
        bytes.first(),
        Some(&TX_LOCATIONS_COMPACT) | Some(&TX_LOCATIONS_WIDE)
    )
}

/// Decodes a `TRANSACTION_LOCATIONS` value or operand in any of its formats: compact, wide, or
/// the RLP list of `(block number, block hash, index)` written before them.
pub(crate) fn decode_tx_locations(bytes: &[u8]) -> Result<Vec<StoredTxLocation>, RLPDecodeError> {
    fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N], RLPDecodeError> {
        bytes.try_into().map_err(|_| RLPDecodeError::InvalidLength)
    }
    let hashless = |entries: &[u8],
                    len: usize,
                    split: usize,
                    wide: bool|
     -> Result<Vec<StoredTxLocation>, RLPDecodeError> {
        if !entries.len().is_multiple_of(len) {
            return Err(RLPDecodeError::InvalidLength);
        }
        entries
            .chunks_exact(len)
            .map(|entry| -> Result<StoredTxLocation, RLPDecodeError> {
                let (number, index) = entry
                    .split_at_checked(split)
                    .ok_or(RLPDecodeError::InvalidLength)?;
                let (block_number, index) = if wide {
                    (
                        u64::from_be_bytes(fixed(number)?),
                        u64::from_be_bytes(fixed(index)?),
                    )
                } else {
                    (
                        u64::from(u32::from_be_bytes(fixed(number)?)),
                        u64::from(u16::from_be_bytes(fixed(index)?)),
                    )
                };
                Ok(StoredTxLocation {
                    block_number,
                    block_hash: None,
                    index,
                })
            })
            .collect()
    };
    match bytes.split_first() {
        Some((&TX_LOCATIONS_COMPACT, entries)) => {
            hashless(entries, COMPACT_TX_LOCATION_LEN, 4, false)
        }
        Some((&TX_LOCATIONS_WIDE, entries)) => hashless(entries, WIDE_TX_LOCATION_LEN, 8, true),
        _ => Ok(<Vec<(BlockNumber, BlockHash, Index)>>::decode(bytes)?
            .into_iter()
            .map(|(block_number, block_hash, index)| StoredTxLocation {
                block_number,
                block_hash: Some(block_hash),
                index,
            })
            .collect()),
    }
}

/// Whether the body of block `block_hash`, at height `number`, holds the transaction
/// `transaction_hash` at `index`, as the read view `read` finds it.
pub(crate) fn block_holds_transaction_at(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number: BlockNumber,
    index: Index,
    transaction_hash: H256,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<bool, StoreError> {
    let Ok(index) = usize::try_from(index) else {
        return Ok(false);
    };
    let Some(bytes) = read_block_body_bytes(read, block_hash, Some(number), chunk_cache)? else {
        return Ok(false);
    };
    let body = BlockBodyRLP::from_bytes(bytes).to()?;
    Ok(body
        .transactions
        .get(index)
        .is_some_and(|transaction| transaction.hash(&NativeCrypto) == transaction_hash))
}

/// Merge function for the `TRANSACTION_LOCATIONS` column family, supporting both legacy RLP
/// lists and compact hashless operands.
pub fn tx_locations_merge_compact(
    existing: Option<&[u8]>,
    operands: impl IntoIterator<Item = impl AsRef<[u8]>>,
) -> Option<Vec<u8>> {
    let operands: Vec<_> = operands.into_iter().collect();
    if existing.is_none()
        && let [only] = operands.as_slice()
    {
        let only = only.as_ref();
        if is_hashless_tx_locations(only) && decode_tx_locations(only).is_ok() {
            return Some(only.to_vec());
        }
    }

    let mut locations: Vec<StoredTxLocation> = Vec::new();
    let mut all_lists = true;
    let inputs = existing
        .map(|bytes| ("existing value", bytes))
        .into_iter()
        .chain(operands.iter().map(|operand| ("operand", operand.as_ref())));
    for (what, bytes) in inputs {
        match decode_tx_locations(bytes) {
            Ok(decoded) => {
                all_lists &= !is_hashless_tx_locations(bytes);
                locations.extend(decoded);
            }
            Err(e) => {
                error!(
                    "tx_locations_merge: failed to decode {what} ({} bytes): {e}; \
                     aborting merge to avoid silent data loss",
                    bytes.len()
                );
                return None;
            }
        }
    }

    if all_lists {
        let mut list: Vec<(BlockNumber, BlockHash, Index)> = Vec::new();
        for location in locations {
            let Some(block_hash) = location.block_hash else {
                continue;
            };
            list.retain(|(_, existing_hash, _)| *existing_hash != block_hash);
            list.push((location.block_number, block_hash, location.index));
        }
        return Some(list.encode_to_vec());
    }
    let mut pairs: Vec<(BlockNumber, Index)> = locations
        .iter()
        .map(|location| (location.block_number, location.index))
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    Some(encode_compact_tx_locations(&pairs))
}

/// The layout version a packed row ([`BODIES_V2`], [`RECEIPTS_V4`]) starts with.
const PACKED_CHUNK_VERSION: u8 = 1;
/// Bytes of one entry of a packed row: a block hash and its payload's length.
const PACKED_CHUNK_ENTRY_LEN: usize = 32 + 4;
/// Packed rows of one table a store keeps in memory (see [`PackedChunkCache`]).
const PACKED_CHUNK_CACHE_CHUNKS: usize = 16;

/// The key of the packed row of chunk `chunk_index`.
pub(crate) fn packed_chunk_key(chunk_index: u64) -> [u8; 8] {
    chunk_index.to_be_bytes()
}

/// The chunk index of the packed row holding block `number`, and the block's place in it.
pub(crate) fn packed_chunk_place(number: BlockNumber) -> (u64, usize) {
    let offset = number % PACKED_CHUNK_BLOCKS;
    (
        number / PACKED_CHUNK_BLOCKS,
        usize::try_from(offset).unwrap_or(usize::MAX),
    )
}

/// Encodes a packed row holding `entries`, each block's hash and payload, in block order, the
/// first being the chunk's first block. A payload may be empty.
pub(crate) fn encode_packed_chunk(entries: &[(BlockHash, &[u8])]) -> Result<Vec<u8>, StoreError> {
    let count = u16::try_from(entries.len())
        .ok()
        .filter(|&count| count > 0 && u64::from(count) <= PACKED_CHUNK_BLOCKS)
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "A packed chunk holds 1 to {PACKED_CHUNK_BLOCKS} blocks, not {}",
                entries.len()
            ))
        })?;
    let payloads_len: usize = entries.iter().map(|(_, payload)| payload.len()).sum();
    let mut chunk = Vec::with_capacity(3 + entries.len() * PACKED_CHUNK_ENTRY_LEN + payloads_len);
    chunk.push(PACKED_CHUNK_VERSION);
    chunk.extend_from_slice(&count.to_be_bytes());
    for (hash, payload) in entries {
        let len = u32::try_from(payload.len()).map_err(|_| {
            StoreError::Custom(format!(
                "A payload of {} bytes is too large to pack",
                payload.len()
            ))
        })?;
        chunk.extend_from_slice(hash.as_bytes());
        chunk.extend_from_slice(&len.to_be_bytes());
    }
    for (_, payload) in entries {
        chunk.extend_from_slice(payload);
    }
    Ok(chunk)
}

/// A packed row, its layout checked: every entry's payload lies within it, and its payloads
/// fill it exactly.
pub(crate) struct PackedChunk<'a> {
    entries: &'a [u8],
    payloads: &'a [u8],
}

impl<'a> PackedChunk<'a> {
    pub(crate) fn parse(chunk: &'a [u8]) -> Result<Self, StoreError> {
        let corrupt = |what: &str| StoreError::Custom(format!("Corrupt packed chunk: {what}"));
        let Some((&version, rest)) = chunk.split_first() else {
            return Err(corrupt("empty"));
        };
        if version != PACKED_CHUNK_VERSION {
            return Err(corrupt(&format!("unknown version {version}")));
        }
        let Some(count) = rest
            .get(..2)
            .map(|count| usize::from(u16::from_be_bytes([count[0], count[1]])))
        else {
            return Err(corrupt("no count"));
        };
        if count == 0 || count as u64 > PACKED_CHUNK_BLOCKS {
            return Err(corrupt(&format!("{count} blocks")));
        }
        let entries_end = 2 + count * PACKED_CHUNK_ENTRY_LEN;
        let (Some(entries), Some(payloads)) = (rest.get(2..entries_end), rest.get(entries_end..))
        else {
            return Err(corrupt("entries cut short"));
        };
        let total = entries
            .as_chunks::<PACKED_CHUNK_ENTRY_LEN>()
            .0
            .iter()
            .try_fold(0usize, |total, entry| {
                total.checked_add(Self::entry_len(entry))
            });
        if total != Some(payloads.len()) {
            return Err(corrupt("payloads do not fill it"));
        }
        Ok(Self { entries, payloads })
    }

    fn entry_len(entry: &[u8]) -> usize {
        let len = u32::from_be_bytes([entry[32], entry[33], entry[34], entry[35]]);
        usize::try_from(len).unwrap_or(usize::MAX)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len() / PACKED_CHUNK_ENTRY_LEN
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (BlockHash, &'a [u8])> + 'a {
        let entries: &'a [u8] = self.entries;
        let payloads: &'a [u8] = self.payloads;
        let mut start = 0usize;
        entries
            .as_chunks::<PACKED_CHUNK_ENTRY_LEN>()
            .0
            .iter()
            .map(move |entry| {
                let len = Self::entry_len(entry);
                let payload = &payloads[start..start + len];
                start += len;
                (BlockHash::from_slice(&entry[..32]), payload)
            })
    }

    pub(crate) fn get(&self, offset: usize) -> Option<(BlockHash, &'a [u8])> {
        self.iter().nth(offset)
    }
}

/// The payload of block `expected_hash` at `offset_in_chunk` in the packed row `chunk`.
pub(crate) fn decode_from_packed_chunk(
    chunk: &[u8],
    expected_hash: BlockHash,
    offset_in_chunk: usize,
) -> Result<Option<&[u8]>, StoreError> {
    Ok(PackedChunk::parse(chunk)?
        .get(offset_in_chunk)
        .filter(|(hash, _)| *hash == expected_hash)
        .map(|(_, payload)| payload))
}

/// Small LRU cache of decompressed 64-block packed rows, paired with a per-table write
/// serialization lock and a monotonic invalidation generation so concurrent writers cannot
/// overwrite sibling unpacks and paused readers cannot re-insert stale packed chunks after an
/// invalidation.
#[derive(Default)]
pub(crate) struct PackedChunkCache {
    write_lock: Mutex<()>,
    generation: std::sync::atomic::AtomicU64,
    chunks: Mutex<std::collections::VecDeque<(u64, Arc<Vec<u8>>)>>,
}

impl std::fmt::Debug for PackedChunkCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let chunks = self.chunks.lock().map_or(0, |chunks| chunks.len());
        f.debug_struct("PackedChunkCache")
            .field("chunks", &chunks)
            .finish()
    }
}

impl PackedChunkCache {
    /// Serializes read–unpack/pack–commit–invalidate sequences across concurrent writers on
    /// this packed history table. When acquiring both body and receipt write locks, callers
    /// must always lock `packed_bodies_cache` before `packed_receipts_cache`.
    pub(crate) fn lock_write(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[inline]
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn get(&self, chunk_index: u64) -> Option<Arc<Vec<u8>>> {
        let mut chunks = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        let position = chunks.iter().position(|(index, _)| *index == chunk_index)?;
        let entry = chunks.remove(position)?;
        let chunk = entry.1.clone();
        chunks.push_back(entry);
        Some(chunk)
    }

    pub(crate) fn insert_if_generation(
        &self,
        chunk_index: u64,
        chunk: Arc<Vec<u8>>,
        expected_generation: u64,
    ) {
        let mut chunks = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.generation.load(std::sync::atomic::Ordering::Acquire) != expected_generation {
            return;
        }
        chunks.retain(|(index, _)| *index != chunk_index);
        if chunks.len() >= PACKED_CHUNK_CACHE_CHUNKS {
            chunks.pop_front();
        }
        chunks.push_back((chunk_index, chunk));
    }

    pub(crate) fn invalidate(&self, chunk_index: u64) {
        let mut chunks = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        chunks.retain(|(index, _)| *index != chunk_index);
    }

    pub(crate) fn clear(&self) {
        let mut chunks = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        chunks.clear();
    }
}

/// The payload a packed row of `table` holds for block `block_hash`, as the read view `read`
/// holds it.
pub(crate) fn read_packed_entry(
    read: &dyn StorageReadView,
    table: &'static str,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<Option<Vec<u8>>, StoreError> {
    let number = match number_hint {
        Some(number) => number,
        None => match read
            .get(BLOCK_NUMBERS, &block_hash.encode_to_vec())?
            .map(decode_block_number)
            .transpose()?
        {
            Some(number) => number,
            None => return Ok(None),
        },
    };
    let (chunk_index, offset) = packed_chunk_place(number);
    // Bypass the mutable live-head chunk cache for pinned snapshot views so a snapshot can
    // neither observe post-snapshot mutations nor refill the shared cache with stale pre-mutation
    // chunk bytes.
    let cache = (!read.is_pinned_snapshot())
        .then_some(chunk_cache)
        .flatten();
    let chunk = match cache.and_then(|cache| cache.get(chunk_index)) {
        Some(chunk) => chunk,
        None => {
            let gen_before = cache.map(PackedChunkCache::generation);
            let Some(bytes) = read.get(table, &packed_chunk_key(chunk_index))? else {
                return Ok(None);
            };
            let chunk = Arc::new(bytes);
            if let (Some(cache), Some(expected_gen)) = (cache, gen_before) {
                cache.insert_if_generation(chunk_index, chunk.clone(), expected_gen);
            }
            chunk
        }
    };
    Ok(decode_from_packed_chunk(&chunk, block_hash, offset)?.map(<[u8]>::to_vec))
}

/// The [`FULLSYNC_REPLAY`] row of block `block_hash`, as the read view `read` holds it.
pub(crate) fn read_replay_row(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
) -> Result<Option<Vec<u8>>, StoreError> {
    let number = match number_hint {
        Some(number) => number,
        None => match read
            .get(BLOCK_NUMBERS, &block_hash.encode_to_vec())?
            .map(decode_block_number)
            .transpose()?
        {
            Some(number) => number,
            None => return Ok(None),
        },
    };
    read.get(FULLSYNC_REPLAY, &replay_key(number, block_hash))
}

/// Resolves the block height for `block_hash` using `number_hint` when given, or
/// `BLOCK_NUMBERS` otherwise.
fn resolve_block_number_for_history(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
) -> Result<Option<BlockNumber>, StoreError> {
    match number_hint {
        Some(number) => Ok(Some(number)),
        None => read
            .get(BLOCK_NUMBERS, &block_hash.encode_to_vec())?
            .map(decode_block_number)
            .transpose(),
    }
}

/// The encoded body of block `block_hash`, checking mutable `BODIES_V2` and `BODIES`, then
/// mounted immutable `HistorySegmentRouter`, then `FULLSYNC_REPLAY`.
pub(crate) fn read_block_body_bytes(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<Option<Vec<u8>>, StoreError> {
    if let Some(body) = read_packed_entry(read, BODIES_V2, block_hash, number_hint, chunk_cache)? {
        return Ok(Some(body));
    }
    if let Some(body) = read.get(BODIES, &block_hash.encode_to_vec())? {
        return Ok(Some(body));
    }
    if let Some(mounted) = read.mounted_history()
        && let Some(number) = resolve_block_number_for_history(read, block_hash, number_hint)?
        && let Some(body) = mounted.body(number, block_hash)?
    {
        return Ok(Some(body));
    }
    let Some(row) = read_replay_row(read, block_hash, number_hint)? else {
        return Ok(None);
    };
    Ok(Some(decode_replay_row(&row)?.0.to_vec()))
}

/// Whether the body of block `block_hash` exists on disk in `BODIES_V2`, `BODIES`, mounted
/// immutable history, or `FULLSYNC_REPLAY`.
pub(crate) fn has_block_body_on_disk(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<bool, StoreError> {
    if read_packed_entry(read, BODIES_V2, block_hash, number_hint, chunk_cache)?.is_some() {
        return Ok(true);
    }
    if read.get_pinned_with(BODIES, &block_hash.encode_to_vec(), &mut |_| {})? {
        return Ok(true);
    }
    if let Some(mounted) = read.mounted_history()
        && let Some(number) = resolve_block_number_for_history(read, block_hash, number_hint)?
        && mounted.body(number, block_hash)?.is_some()
    {
        return Ok(true);
    }
    Ok(read_replay_row(read, block_hash, number_hint)?.is_some())
}

/// The encoded receipts (a [`RECEIPTS_V3`] value, empty for a block without receipts) of block
/// `block_hash` while a [`FULLSYNC_REPLAY`] row holds them.
pub(crate) fn read_replay_receipts(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
) -> Result<Option<Vec<u8>>, StoreError> {
    let Some(row) = read_replay_row(read, block_hash, number_hint)? else {
        return Ok(None);
    };
    Ok(Some(decode_replay_row(&row)?.1.to_vec()))
}

/// Returns `true` if any legacy per-receipt [`RECEIPTS_V2`] row exists for `block_hash`.
pub(crate) fn has_legacy_receipts_v2(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
) -> Result<bool, StoreError> {
    let prefix = block_hash.as_bytes();
    if let Some(entry) = read.prefix_iterator(RECEIPTS_V2, prefix)?.next() {
        let (key, _) = entry?;
        return Ok(key.starts_with(prefix));
    }
    Ok(false)
}

/// The receipt at `index` of block `block_hash`, checking `RECEIPTS_V4`, `RECEIPTS_V3`,
/// `RECEIPTS_V2`, and `FULLSYNC_REPLAY` in that exact precedence order.
pub(crate) fn read_receipt_at(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    index: Index,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<Option<Receipt>, StoreError> {
    let position = usize::try_from(index).unwrap_or(usize::MAX);
    if let Some(packed) =
        read_packed_entry(read, RECEIPTS_V4, block_hash, number_hint, chunk_cache)?
    {
        if packed.is_empty() {
            return Ok(None);
        }
        return decode_receipt_at(&packed, position);
    }
    if let Some(packed) = read.get(RECEIPTS_V3, block_hash.as_bytes())? {
        return decode_receipt_at(&packed, position);
    }
    if has_legacy_receipts_v2(read, block_hash)? {
        return match read.get(RECEIPTS_V2, &receipt_key(&block_hash, index))? {
            Some(bytes) => Ok(Some(Receipt::decode_storage(bytes.as_slice())?)),
            None => Ok(None),
        };
    }
    if let Some(mounted) = read.mounted_history()
        && let Some(number) = resolve_block_number_for_history(read, block_hash, number_hint)?
        && let Some(packed) = mounted.receipts(number, block_hash)?
    {
        if packed.is_empty() {
            return Ok(None);
        }
        return decode_receipt_at(&packed, position);
    }
    match read_replay_receipts(read, block_hash, number_hint)? {
        Some(packed) if !packed.is_empty() => decode_receipt_at(&packed, position),
        _ => Ok(None),
    }
}

/// All receipts of `block_hash` starting at `start_index`, checking `RECEIPTS_V4`,
/// `RECEIPTS_V3`, `RECEIPTS_V2`, mounted immutable history, and `FULLSYNC_REPLAY` in that
/// exact precedence order.
pub(crate) fn read_block_receipts_from_disk(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    start_index: Index,
    max_count: Option<usize>,
    chunk_cache: Option<&PackedChunkCache>,
) -> Result<Option<Vec<Receipt>>, StoreError> {
    let start = usize::try_from(start_index).unwrap_or(usize::MAX);
    if let Some(packed) =
        read_packed_entry(read, RECEIPTS_V4, block_hash, number_hint, chunk_cache)?
    {
        if packed.is_empty() {
            return Ok(Some(Vec::new()));
        }
        return Ok(Some(decode_block_receipts_from(&packed, start, max_count)?));
    }
    if let Some(packed) = read.get(RECEIPTS_V3, block_hash.as_bytes())? {
        return Ok(Some(decode_block_receipts_from(&packed, start, max_count)?));
    }
    if has_legacy_receipts_v2(read, block_hash)? {
        // Authoritative legacy/sparse per-receipt RECEIPTS_V2 rows take precedence over mounted/replay.
        return Ok(None);
    }
    if let Some(mounted) = read.mounted_history()
        && let Some(number) = resolve_block_number_for_history(read, block_hash, number_hint)?
        && let Some(packed) = mounted.receipts(number, block_hash)?
    {
        if packed.is_empty() {
            return Ok(Some(Vec::new()));
        }
        return Ok(Some(decode_block_receipts_from(&packed, start, max_count)?));
    }
    if let Some(packed) = read_replay_receipts(read, block_hash, number_hint)? {
        if packed.is_empty() {
            return Ok(Some(Vec::new()));
        }
        return Ok(Some(decode_block_receipts_from(&packed, start, max_count)?));
    }
    Ok(None)
}

/// Lazily visits receipts of `block_hash` starting at `start_index` from packed tables
/// (`RECEIPTS_V4`, `RECEIPTS_V3`, mounted immutable history, `FULLSYNC_REPLAY`), decoding each
/// receipt only right before invoking `visit` and stopping immediately on
/// `ControlFlow::Break(())`.
///
/// Returns `Ok(true)` if the block's receipts were served from a packed table or mounted
/// history, or `Ok(false)` when the caller should fall back to legacy per-receipt `RECEIPTS_V2`
/// rows.
pub(crate) fn visit_packed_receipts_from_disk<F>(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
    start_index: Index,
    chunk_cache: Option<&PackedChunkCache>,
    mut visit: F,
) -> Result<bool, StoreError>
where
    F: FnMut(Receipt) -> std::ops::ControlFlow<()>,
{
    let (packed, allow_empty_sentinel) = if let Some(p) =
        read_packed_entry(read, RECEIPTS_V4, block_hash, number_hint, chunk_cache)?
    {
        (p, true)
    } else if let Some(p) = read.get(RECEIPTS_V3, block_hash.as_bytes())? {
        (p, false)
    } else if has_legacy_receipts_v2(read, block_hash)? {
        return Ok(false);
    } else if let Some(mounted) = read.mounted_history()
        && let Some(number) = resolve_block_number_for_history(read, block_hash, number_hint)?
        && let Some(p) = mounted.receipts(number, block_hash)?
    {
        (p, true)
    } else if let Some(p) = read_replay_receipts(read, block_hash, number_hint)? {
        (p, true)
    } else {
        return Ok(false);
    };
    if allow_empty_sentinel && packed.is_empty() {
        return Ok(true);
    }
    let start = usize::try_from(start_index).unwrap_or(usize::MAX);
    let mut frames = PackedReceipts::new(&packed)?;
    let mut stopped_early = false;
    for (position, frame) in frames.by_ref().enumerate() {
        let frame = frame?;
        if position < start {
            continue;
        }
        if visit(Receipt::decode_storage(frame)?).is_break() {
            stopped_early = true;
            break;
        }
    }
    if !stopped_early && !frames.rest.is_empty() {
        return Err(corrupt_packed_receipts("bytes past the last receipt"));
    }
    Ok(true)
}

/// Checks a [`RECEIPTS_V3`] payload's framing without decoding receipts.
pub(crate) fn check_packed_receipts(packed: &[u8]) -> Result<(), StoreError> {
    if packed.is_empty() {
        return Ok(());
    }
    decode_block_receipts_from(packed, usize::MAX, Some(0)).map(|_| ())
}

/// Chunk indices of packed rows whose blocks `numbers` holds every one of, each once.
pub(crate) fn complete_chunks(
    numbers: impl IntoIterator<Item = BlockNumber>,
) -> rustc_hash::FxHashSet<u64> {
    let mut seen: rustc_hash::FxHashSet<BlockNumber> = Default::default();
    let mut counts: rustc_hash::FxHashMap<u64, u64> = Default::default();
    let mut duplicated: rustc_hash::FxHashSet<u64> = Default::default();
    for number in numbers {
        let (chunk_index, _) = packed_chunk_place(number);
        if seen.insert(number) {
            *counts.entry(chunk_index).or_default() += 1;
        } else {
            duplicated.insert(chunk_index);
        }
    }
    counts
        .into_iter()
        .filter(|&(chunk_index, count)| {
            count == PACKED_CHUNK_BLOCKS && !duplicated.contains(&chunk_index)
        })
        .map(|(chunk_index, _)| chunk_index)
        .collect()
}

/// The chunks of [`complete_chunks`] of `numbers` a write may pack into rows of `table`.
pub(crate) fn packable_chunks(
    read: &dyn StorageReadView,
    table: &'static str,
    numbers: impl IntoIterator<Item = BlockNumber>,
    staged: &mut rustc_hash::FxHashSet<u64>,
) -> Result<rustc_hash::FxHashSet<u64>, StoreError> {
    let mut packable = rustc_hash::FxHashSet::default();
    for chunk_index in complete_chunks(numbers) {
        if staged.contains(&chunk_index)
            || read.get_pinned_with(table, &packed_chunk_key(chunk_index), &mut |_| {})?
        {
            continue;
        }
        staged.insert(chunk_index);
        packable.insert(chunk_index);
    }
    Ok(packable)
}

/// Stages in `tx` one row of `table` for each full chunk `blocks` holds.
pub(crate) fn stage_chunks(
    tx: &mut dyn StorageWriteBatch,
    table: &'static str,
    mut blocks: Vec<(BlockNumber, BlockHash, &[u8])>,
) -> Result<(), StoreError> {
    blocks.sort_by_key(|(number, _, _)| *number);
    let chunk_size = usize::try_from(PACKED_CHUNK_BLOCKS).unwrap_or(usize::MAX);
    for run in blocks.chunks(chunk_size) {
        let Some(&(first, _, _)) = run.first() else {
            continue;
        };
        let (chunk_index, offset) = packed_chunk_place(first);
        let consecutive = run
            .iter()
            .zip(first..)
            .all(|((number, _, _), expected)| *number == expected);
        if run.len() != chunk_size || offset != 0 || !consecutive {
            return Err(StoreError::Custom(format!(
                "Chunk {chunk_index} of {table} is not one full run of blocks"
            )));
        }
        let entries: Vec<(BlockHash, &[u8])> = run
            .iter()
            .map(|&(_, hash, payload)| (hash, payload))
            .collect();
        tx.put(
            table,
            &packed_chunk_key(chunk_index),
            &encode_packed_chunk(&entries)?,
        )?;
    }
    Ok(())
}

/// Stages in `tx` the removal of the row of `table` packing block `hash` at height `number`,
/// relocating every entry via `relocate`.
pub(crate) fn unpack_chunk_holding(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    table: &'static str,
    number: BlockNumber,
    hash: BlockHash,
    mut relocate: impl FnMut(BlockHash, &[u8]) -> Option<(&'static str, Vec<u8>)>,
) -> Result<Option<u64>, StoreError> {
    let (chunk_index, offset) = packed_chunk_place(number);
    let key = packed_chunk_key(chunk_index);
    let Some(row) = read.get(table, &key)? else {
        return Ok(None);
    };
    let chunk = PackedChunk::parse(&row)?;
    if !chunk
        .get(offset)
        .is_some_and(|(packed_hash, _)| packed_hash == hash)
    {
        return Ok(None);
    }
    for (packed_hash, payload) in chunk.iter() {
        if let Some((to_table, to_key)) = relocate(packed_hash, payload) {
            tx.put(to_table, &to_key, payload)?;
        }
    }
    tx.delete(table, &key)?;
    Ok(Some(chunk_index))
}

/// Resolves `block_hash`'s block number from `number_hint` or `BLOCK_NUMBERS`.
fn resolve_block_number(
    read: &dyn StorageReadView,
    block_hash: BlockHash,
    number_hint: Option<BlockNumber>,
) -> Result<Option<BlockNumber>, StoreError> {
    match number_hint {
        Some(number) => Ok(Some(number)),
        None => read
            .get(BLOCK_NUMBERS, &block_hash.encode_to_vec())?
            .map(decode_block_number)
            .transpose(),
    }
}

/// Atomically unpacks any [`BODIES_V2`] chunk packing `(number, hash)` into per-block [`BODIES`]
/// rows for every other block in that chunk and deletes the packed chunk row. Returns the
/// unpacked `chunk_index` so the caller can invalidate `packed_bodies_cache`.
pub(crate) fn unpack_bodies_chunk_excluding(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    number_hint: Option<BlockNumber>,
    hash: BlockHash,
) -> Result<Option<u64>, StoreError> {
    let Some(number) = resolve_block_number(read, hash, number_hint)? else {
        return Ok(None);
    };
    unpack_chunk_holding(tx, read, BODIES_V2, number, hash, |packed_hash, _| {
        (packed_hash != hash).then(|| (BODIES, packed_hash.encode_to_vec()))
    })
}

/// Atomically unpacks any [`RECEIPTS_V4`] chunk packing `(number, hash)` into per-block
/// [`RECEIPTS_V3`] rows for every other non-empty block in that chunk and deletes the packed
/// chunk row. Returns `(Some(chunk_index), target_payload)` so the caller can invalidate
/// `packed_receipts_cache` and optionally inspect `hash`'s prior packed receipts.
pub(crate) fn unpack_receipts_chunk_excluding(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    number_hint: Option<BlockNumber>,
    hash: BlockHash,
) -> Result<(Option<u64>, Option<Vec<u8>>), StoreError> {
    let Some(number) = resolve_block_number(read, hash, number_hint)? else {
        return Ok((None, None));
    };
    let mut target_payload = None;
    let unpacked = unpack_chunk_holding(
        tx,
        read,
        RECEIPTS_V4,
        number,
        hash,
        |packed_hash, payload| {
            if packed_hash == hash {
                target_payload = Some(payload.to_vec());
                None
            } else if payload.is_empty() {
                None
            } else {
                Some((RECEIPTS_V3, packed_hash.as_bytes().to_vec()))
            }
        },
    )?;
    Ok((unpacked, target_payload))
}

/// Stages deletion of every legacy [`RECEIPTS_V2`] row belonging to `block_hash`.
pub(crate) fn delete_legacy_receipts_v2(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    block_hash: BlockHash,
) -> Result<(), StoreError> {
    let prefix = block_hash.as_bytes();
    for result in read.prefix_iterator(RECEIPTS_V2, prefix)? {
        let (key, _) = result?;
        if !key.starts_with(prefix) {
            break;
        }
        tx.delete(RECEIPTS_V2, &key)?;
    }
    Ok(())
}

/// Atomically unpacks every [`BODIES_V2`] chunk touched by `targets`, relocating only siblings
/// NOT in `targets` to [`BODIES`] so multi-block batches touching the same chunk never overwrite
/// each other's newly staged writes. Returns all unpacked chunk indices for cache invalidation.
pub(crate) fn unpack_bodies_chunks_excluding_batch(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    targets: &[(BlockNumber, BlockHash)],
) -> Result<Vec<u64>, StoreError> {
    unpack_chunks_excluding_batch(tx, read, BODIES_V2, targets, |packed_hash, _| {
        Some((BODIES, packed_hash.encode_to_vec()))
    })
}

/// Atomically unpacks every [`RECEIPTS_V4`] chunk touched by `targets`, relocating only non-empty
/// siblings NOT in `targets` to [`RECEIPTS_V3`]. Returns all unpacked chunk indices.
pub(crate) fn unpack_receipts_chunks_excluding_batch(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    targets: &[(BlockNumber, BlockHash)],
) -> Result<Vec<u64>, StoreError> {
    unpack_chunks_excluding_batch(tx, read, RECEIPTS_V4, targets, |packed_hash, payload| {
        (!payload.is_empty()).then(|| (RECEIPTS_V3, packed_hash.as_bytes().to_vec()))
    })
}

fn unpack_chunks_excluding_batch(
    tx: &mut dyn StorageWriteBatch,
    read: &dyn StorageReadView,
    table: &'static str,
    targets: &[(BlockNumber, BlockHash)],
    mut relocate: impl FnMut(BlockHash, &[u8]) -> Option<(&'static str, Vec<u8>)>,
) -> Result<Vec<u64>, StoreError> {
    let mut by_chunk: rustc_hash::FxHashMap<u64, rustc_hash::FxHashSet<BlockHash>> =
        Default::default();
    for &(number, hash) in targets {
        let (chunk_index, _) = packed_chunk_place(number);
        by_chunk.entry(chunk_index).or_default().insert(hash);
    }
    let mut unpacked = Vec::new();
    for (chunk_index, excluded) in by_chunk {
        let key = packed_chunk_key(chunk_index);
        let Some(row) = read.get(table, &key)? else {
            continue;
        };
        let chunk = PackedChunk::parse(&row)?;
        if !chunk.iter().any(|(hash, _)| excluded.contains(&hash)) {
            continue;
        }
        for (packed_hash, payload) in chunk.iter() {
            if excluded.contains(&packed_hash) {
                continue;
            }
            if let Some((to_table, to_key)) = relocate(packed_hash, payload) {
                tx.put(to_table, &to_key, payload)?;
            }
        }
        tx.delete(table, &key)?;
        unpacked.push(chunk_index);
    }
    Ok(unpacked)
}

/// First byte of a [`RECEIPTS_V3`] value: the layout of what follows it.
const PACKED_RECEIPTS_VERSION: u8 = 0x01;

/// Encodes a block's receipts as one [`RECEIPTS_V3`] value (`None` when empty).
pub fn encode_block_receipts(receipts: &[Receipt]) -> Result<Option<Vec<u8>>, StoreError> {
    if receipts.is_empty() {
        return Ok(None);
    }
    encode_block_receipts_authoritative(receipts).map(Some)
}

/// Encodes a block's receipts as an authoritative [`RECEIPTS_V3`] value, including an explicit
/// zero-count frame (`[PACKED_RECEIPTS_VERSION, 0, 0, 0, 0]`) when `receipts` is empty so
/// explicit receipt replacements shadow any retained `FULLSYNC_REPLAY` row.
pub(crate) fn encode_block_receipts_authoritative(
    receipts: &[Receipt],
) -> Result<Vec<u8>, StoreError> {
    let too_large = |what: &str| StoreError::Custom(format!("a block's {what} overflow a u32"));
    let count = u32::try_from(receipts.len()).map_err(|_| too_large("receipts"))?;
    let mut packed = Vec::with_capacity(5 + receipts.len() * 128);
    packed.push(PACKED_RECEIPTS_VERSION);
    packed.extend_from_slice(&count.to_be_bytes());
    for receipt in receipts {
        let encoded = receipt.encode_storage();
        let len = u32::try_from(encoded.len()).map_err(|_| too_large("receipt bytes"))?;
        packed.extend_from_slice(&len.to_be_bytes());
        packed.extend_from_slice(&encoded);
    }
    Ok(packed)
}

struct PackedReceipts<'a> {
    rest: &'a [u8],
    left: u32,
}

fn corrupt_packed_receipts(what: &str) -> StoreError {
    StoreError::Custom(format!("corrupt packed receipts: {what}"))
}

impl<'a> PackedReceipts<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, StoreError> {
        let (&version, rest) = bytes
            .split_first()
            .ok_or_else(|| corrupt_packed_receipts("empty value"))?;
        if version != PACKED_RECEIPTS_VERSION {
            return Err(corrupt_packed_receipts(&format!(
                "unknown version {version}"
            )));
        }
        let (count, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| corrupt_packed_receipts("no receipt count"))?;
        Ok(Self {
            rest,
            left: u32::from_be_bytes(*count),
        })
    }

    fn capacity(&self) -> usize {
        usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(self.rest.len() / 4)
    }
}

impl<'a> Iterator for PackedReceipts<'a> {
    type Item = Result<&'a [u8], StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let Some((len, rest)) = self.rest.split_first_chunk::<4>() else {
            self.left = 0;
            return Some(Err(corrupt_packed_receipts("a receipt's length is cut")));
        };
        let len = usize::try_from(u32::from_be_bytes(*len)).unwrap_or(usize::MAX);
        if rest.len() < len {
            self.left = 0;
            return Some(Err(corrupt_packed_receipts(
                "a receipt runs past the value",
            )));
        }
        let (receipt, rest) = rest.split_at(len);
        self.rest = rest;
        Some(Ok(receipt))
    }
}

/// Decodes receipts of a [`RECEIPTS_V3`] value from `start`, at most `max_count`.
pub fn decode_block_receipts_from(
    bytes: &[u8],
    start: usize,
    max_count: Option<usize>,
) -> Result<Vec<Receipt>, StoreError> {
    let mut packed = PackedReceipts::new(bytes)?;
    let end = max_count.map_or(usize::MAX, |max| start.saturating_add(max));
    let mut receipts = Vec::with_capacity(packed.capacity().min(end.saturating_sub(start)));
    for (position, receipt) in packed.by_ref().enumerate() {
        let receipt = receipt?;
        if (start..end).contains(&position) {
            receipts.push(Receipt::decode_storage(receipt)?);
        }
    }
    if !packed.rest.is_empty() {
        return Err(corrupt_packed_receipts("bytes past the last receipt"));
    }
    Ok(receipts)
}

/// Decodes all receipts of a [`RECEIPTS_V3`] value in index order.
pub fn decode_block_receipts(bytes: &[u8]) -> Result<Vec<Receipt>, StoreError> {
    decode_block_receipts_from(bytes, 0, None)
}

/// Decodes the receipt at `index` of a [`RECEIPTS_V3`] value.
pub fn decode_receipt_at(bytes: &[u8], index: usize) -> Result<Option<Receipt>, StoreError> {
    for (position, receipt) in PackedReceipts::new(bytes)?.enumerate() {
        let receipt = receipt?;
        if position == index {
            return Ok(Some(Receipt::decode_storage(receipt)?));
        }
    }
    Ok(None)
}

/// The chain history retention `read` records, if any.
pub(crate) fn read_recorded_chain_history(
    read: &dyn StorageReadView,
) -> Result<Option<RecordedChainHistory>, StoreError> {
    read.get(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::ChainHistoryRetention),
    )?
    .map(|bytes| RecordedChainHistory::decode(&bytes))
    .transpose()
}

/// Which blocks' payloads `read` keeps for good.
pub(crate) fn read_chain_history_retention(
    read: &dyn StorageReadView,
) -> Result<ChainHistoryRetention, StoreError> {
    Ok(read_recorded_chain_history(read)?
        .map_or(ChainHistoryRetention::All, |record| record.retention()))
}

/// Whether `read` holds the body of a block other than genesis in permanent or replay tables.
pub(crate) fn read_holds_payload_above_genesis(
    read: &dyn StorageReadView,
) -> Result<bool, StoreError> {
    Ok(read_highest_replayed(read)? > 0 || read_holds_payload_kept_for_good(read)?)
}

/// Highest block whose body and receipts `read` holds in a replay row, or held in one since deleted.
pub(crate) fn read_highest_replayed(read: &dyn StorageReadView) -> Result<BlockNumber, StoreError> {
    let held = match read.last_key(FULLSYNC_REPLAY)? {
        Some(key) => replay_key_number(&key)?,
        None => 0,
    };
    Ok(held.max(read_replay_pruned_through(read)?.unwrap_or(0)))
}

pub(crate) fn read_holds_payload_kept_for_good(
    read: &dyn StorageReadView,
) -> Result<bool, StoreError> {
    if read.first_key(BODIES_V2)?.is_some() {
        return Ok(true);
    }
    let genesis = read.get(CANONICAL_BLOCK_HASHES, &0u64.to_le_bytes())?;
    for entry in read.prefix_iterator(BODIES, &[])?.take(2) {
        let (key, _) = entry?;
        if genesis.as_deref() != Some(&key[..]) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Highest block whose [`FULLSYNC_REPLAY`] row `read` no longer holds, once any is gone.
pub(crate) fn read_replay_pruned_through(
    read: &dyn StorageReadView,
) -> Result<Option<BlockNumber>, StoreError> {
    read.get(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::FullSyncReplayPrunedThrough),
    )?
    .map(decode_block_number)
    .transpose()
}

/// Planned deletion of [`FULLSYNC_REPLAY`] rows that no startup recovery can replay again.
pub(crate) struct ReplayPrune {
    pub from_block: BlockNumber,
    pub discard_through: BlockNumber,
    pub earliest: Option<BlockNumber>,
    pub tx_index_floor: Option<BlockNumber>,
}

/// Computes what [`FULLSYNC_REPLAY`] rows may be deleted safely.
///
/// On inline-Merkle v2 (`ethrexdb`), callers pass `durable_state_edge` (`Some((num, hash))`
/// from `inline_merkle_v2_durable_head_block`) and `durable_archive_edge` (highest durable
/// archive block when an archive is attached), so replay rows needed to rebuild state or
/// archive history after a crash are never pruned prematurely.
pub(crate) fn plan_replay_prune(
    read_view: &dyn StorageReadView,
    irreversible: Option<BlockNumber>,
    durable_state_edge: Option<(BlockNumber, BlockHash)>,
    durable_archive_edge: Option<BlockNumber>,
) -> Result<Option<ReplayPrune>, StoreError> {
    let ChainHistoryRetention::PostMerge { first_pos_block } =
        read_chain_history_retention(read_view)?
    else {
        return Ok(None);
    };
    let pruned_through = read_replay_pruned_through(read_view)?;
    if pruned_through.is_some_and(|pruned| pruned.saturating_add(1) >= first_pos_block) {
        return Ok(None);
    }
    let (disk_edge, disk_edge_hash) = match durable_state_edge {
        Some((num, hash)) => (num, hash),
        None => match (
            read_disk_edge_block(read_view)?,
            read_disk_edge_block_hash(read_view)?,
        ) {
            (Some(num), Some(hash)) => (num, hash),
            _ => return Ok(None),
        },
    };
    let canonical = read_view
        .get(CANONICAL_BLOCK_HASHES, &disk_edge.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes))
        .transpose()?;
    if canonical != Some(disk_edge_hash) {
        return Ok(None);
    }
    let effective_disk_edge = match durable_archive_edge {
        Some(archive_edge) => disk_edge.min(archive_edge),
        None => disk_edge,
    };
    let read_number = |index| -> Result<Option<BlockNumber>, StoreError> {
        read_view
            .get(CHAIN_DATA, &chain_data_key(index))?
            .map(decode_block_number)
            .transpose()
    };
    let Some(head) = read_number(ChainDataIndex::LatestBlockNumber)? else {
        return Ok(None);
    };
    let irreversible = match irreversible {
        Some(irreversible) => irreversible,
        None => match read_number(ChainDataIndex::FinalizedBlockNumber)? {
            Some(finalized) => finalized,
            None => return Ok(None),
        },
    };
    let reorg_floor = match read_view.first_key(STATE_HISTORY)? {
        Some(lowest) => state_history_key_number(&lowest)?.saturating_sub(1),
        None => effective_disk_edge,
    };
    let Some(discard_through) = replay_discard_through(&ReplayPruneBounds {
        first_pos_block,
        disk_edge: effective_disk_edge,
        head,
        irreversible,
        reorg_floor,
        pruned_through,
    }) else {
        return Ok(None);
    };
    let earliest_left = discard_through.saturating_add(1).min(head);
    let earliest = read_number(ChainDataIndex::EarliestBlockNumber)?
        .is_none_or(|earliest| earliest < earliest_left)
        .then_some(earliest_left);
    let tx_index_floor = read_number(ChainDataIndex::TxIndexFloor)?
        .is_none_or(|floor| floor < first_pos_block)
        .then_some(first_pos_block);
    Ok(Some(ReplayPrune {
        from_block: pruned_through.map_or(0, |pruned| pruned.saturating_add(1)),
        discard_through,
        earliest,
        tx_index_floor,
    }))
}

/// Stages in `write_tx` the deletion [`plan_replay_prune`] allows, with the rows' frontier and
/// the history bounds that move with it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_replay_prune<'a>(
    backend: &dyn StorageBackend,
    write_tx: &mut dyn StorageWriteBatch,
    skip_journal_upto: Option<BlockNumber>,
    durable_state_edge: Option<(BlockNumber, BlockHash)>,
    durable_archive_edge: Option<BlockNumber>,
    pruning_paused: &std::sync::atomic::AtomicBool,
    prune_lock: &'a Mutex<()>,
    wal_synced: bool,
) -> Result<Option<std::sync::MutexGuard<'a, ()>>, StoreError> {
    let planned = || {
        if pruning_paused.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        backend
            .begin_read()
            .and_then(|read| {
                plan_replay_prune(
                    read.as_ref(),
                    skip_journal_upto,
                    durable_state_edge,
                    durable_archive_edge,
                )
            })
            .unwrap_or_else(|err| {
                warn!("could not read what replay rows a commit may delete: {err}");
                None
            })
    };
    if planned().is_none() {
        return Ok(None);
    }
    if !wal_synced && let Err(err) = backend.sync_wal() {
        warn!("could not sync the database log before deleting replay rows: {err}");
        return Ok(None);
    }
    let settled = prune_lock.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(prune) = planned() else {
        return Ok(None);
    };
    write_tx.delete_range(
        FULLSYNC_REPLAY,
        &prune.from_block.to_be_bytes(),
        &replay_key_above(prune.discard_through),
    )?;
    write_tx.put(
        CHAIN_DATA,
        &chain_data_key(ChainDataIndex::FullSyncReplayPrunedThrough),
        &prune.discard_through.to_le_bytes(),
    )?;
    if let Some(earliest) = prune.earliest {
        write_tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::EarliestBlockNumber),
            &earliest.to_le_bytes(),
        )?;
    }
    if let Some(floor) = prune.tx_index_floor {
        write_tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::TxIndexFloor),
            &floor.to_le_bytes(),
        )?;
    }
    debug!(
        discard_through = prune.discard_through,
        "Deleting the replay rows of blocks no recovery executes again"
    );
    Ok(Some(settled))
}

#[cfg(test)]
mod tests {
    use ethrex_common::{
        H256,
        types::{Block, BlockBody, BlockHeader, Genesis, LegacyTransaction, Receipt, Transaction},
    };

    use super::*;
    use crate::{EngineType, Store, api::tables::HEADERS, store::BackfilledBlock};

    fn tx_with_nonce(nonce: u64) -> Transaction {
        Transaction::LegacyTransaction(LegacyTransaction {
            nonce,
            gas: 21_000,
            ..Default::default()
        })
    }

    fn receipt_with_gas(cumulative_gas_used: u64) -> Receipt {
        Receipt::new(
            ethrex_common::types::TxType::Legacy,
            true,
            cumulative_gas_used,
            Vec::new(),
        )
    }

    async fn seed_packed_chunk_store() -> (Store, Vec<Block>) {
        let mut store = Store::new("packed-history-test", EngineType::InMemory).unwrap();
        store
            .add_initial_state(Genesis {
                gas_limit: 30_000_000,
                ..Default::default()
            })
            .await
            .unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();

        let mut blocks = Vec::new();
        let mut parent_hash = genesis.hash();
        let mut canonical = Vec::new();
        // Build blocks 64..128 (one complete packed chunk index = 1).
        for number in 1..128u64 {
            let header = BlockHeader {
                number,
                parent_hash,
                state_root: genesis.state_root,
                gas_limit: 30_000_000,
                ..Default::default()
            };
            let body = BlockBody {
                transactions: vec![tx_with_nonce(number), tx_with_nonce(number + 10_000)],
                ..Default::default()
            };
            let block = Block::new(header, body);
            parent_hash = block.hash();
            canonical.push((number, block.hash()));
            blocks.push(block);
        }

        // Write headers + block_numbers + canonical hashes, and pack chunk 1 (blocks 64..128)
        // directly into BODIES_V2 and RECEIPTS_V4 (with zero per-block BODIES / RECEIPTS_V2 rows).
        {
            let backend = store.backend_for_integrity();
            let mut tx = backend.begin_write().unwrap();
            let mut body_entries: Vec<(BlockNumber, BlockHash, Vec<u8>)> = Vec::new();
            let mut receipt_entries: Vec<(BlockNumber, BlockHash, Vec<u8>)> = Vec::new();
            for block in &blocks {
                let hash = block.hash();
                let number = block.header.number;
                let hash_key = hash.encode_to_vec();
                tx.put(HEADERS, &hash_key, &block.header.encode_to_vec())
                    .unwrap();
                tx.put(BLOCK_NUMBERS, &hash_key, &number.to_le_bytes())
                    .unwrap();
                tx.put(
                    CANONICAL_BLOCK_HASHES,
                    number.to_le_bytes().as_slice(),
                    &hash.encode_to_vec(),
                )
                .unwrap();
                if (64..128).contains(&number) {
                    body_entries.push((
                        number,
                        hash,
                        crate::rlp::BlockBodyRLP::from(block.body.clone()).into_vec(),
                    ));
                    let receipts = vec![
                        receipt_with_gas(number * 21_000),
                        receipt_with_gas(number * 21_000 + 5_000),
                    ];
                    let packed_r = encode_block_receipts(&receipts)
                        .unwrap()
                        .unwrap_or_default();
                    receipt_entries.push((number, hash, packed_r));
                }
            }
            let body_refs: Vec<(BlockNumber, BlockHash, &[u8])> = body_entries
                .iter()
                .map(|(n, h, b)| (*n, *h, b.as_slice()))
                .collect();
            let receipt_refs: Vec<(BlockNumber, BlockHash, &[u8])> = receipt_entries
                .iter()
                .map(|(n, h, b)| (*n, *h, b.as_slice()))
                .collect();
            stage_chunks(tx.as_mut(), BODIES_V2, body_refs).unwrap();
            stage_chunks(tx.as_mut(), RECEIPTS_V4, receipt_refs).unwrap();
            tx.commit().unwrap();
        }
        (store, blocks)
    }

    #[tokio::test]
    async fn packed_chunks_serve_bulk_bodies_and_tx_lookups_and_unpack_cleanly_on_mutation() {
        let (store, blocks) = seed_packed_chunk_store().await;
        let b70 = &blocks[69];
        let b71 = &blocks[70];
        let b72 = &blocks[71];
        assert_eq!(b70.header.number, 70);

        // 1. Bulk body readers and tx-by-location / selected-tx readers read straight from BODIES_V2.
        let range = store.get_block_bodies(70, 72).await.unwrap();
        assert_eq!(range.len(), 3);
        assert_eq!(range[0].as_ref(), Some(&b70.body));
        assert_eq!(range[1].as_ref(), Some(&b71.body));
        assert_eq!(range[2].as_ref(), Some(&b72.body));

        let by_hash = store
            .get_block_bodies_by_hash(vec![b70.hash(), b72.hash()])
            .await
            .unwrap();
        assert_eq!(by_hash, vec![b70.body.clone(), b72.body.clone()]);

        assert_eq!(
            store
                .get_transaction_by_location(b70.hash(), 1)
                .await
                .unwrap(),
            Some(b70.body.transactions[1].clone())
        );
        assert_eq!(
            store
                .get_transaction_by_location_sync(b71.hash(), 0)
                .unwrap(),
            Some(b71.body.transactions[0].clone())
        );
        assert_eq!(
            store
                .get_block_transactions_at(b70.hash(), vec![0, 1])
                .await
                .unwrap(),
            Some((
                2,
                vec![
                    Some(b70.body.transactions[0].clone()),
                    Some(b70.body.transactions[1].clone()),
                ]
            ))
        );
        assert_eq!(
            store
                .get_block_transactions_at_sync(b72.hash(), &[1])
                .unwrap(),
            Some((2, vec![Some(b72.body.transactions[1].clone())]))
        );

        // Warm receipt cache on chunk 1 before mutating receipts.
        assert_eq!(
            store
                .get_receipt(70, 1)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(70 * 21_000 + 5_000)
        );

        // 2. Single-body overwrite via `add_block_body` unpacks chunk 1, invalidates cache, and keeps siblings intact.
        let replacement_body = BlockBody {
            transactions: vec![tx_with_nonce(999_999)],
            ..Default::default()
        };
        store
            .add_block_body(b70.hash(), replacement_body.clone())
            .await
            .unwrap();
        assert_eq!(
            store.get_block_body(70).await.unwrap(),
            Some(replacement_body.clone())
        );
        assert_eq!(
            store
                .get_transaction_by_location(b70.hash(), 0)
                .await
                .unwrap(),
            Some(tx_with_nonce(999_999))
        );
        assert_eq!(
            store.get_block_body(71).await.unwrap(),
            Some(b71.body.clone()),
            "sibling block in unpacked BODIES_V2 chunk must survive intact"
        );

        // 3. Single-receipt overwrite via `add_receipt` unpacks RECEIPTS_V4 chunk 1 without losing sibling blocks or other receipt indices.
        store
            .add_receipt(b70.hash(), 1, receipt_with_gas(777_777))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_receipt(70, 0)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(70 * 21_000),
            "unmodified receipt index 0 must be preserved when unpacking"
        );
        assert_eq!(
            store
                .get_receipt(70, 1)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(777_777)
        );
        assert_eq!(
            store
                .get_receipt(71, 1)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(71 * 21_000 + 5_000),
            "sibling block receipts in unpacked RECEIPTS_V4 chunk must survive"
        );

        // 4. Whole-block receipt replacement via `add_receipts` replaces prior receipts cleanly.
        store
            .add_receipts(b71.hash(), vec![receipt_with_gas(888_888)])
            .await
            .unwrap();
        let b71_receipts = store.get_receipts_for_block(&b71.hash()).await.unwrap();
        assert_eq!(b71_receipts.len(), 1);
        assert_eq!(b71_receipts[0].cumulative_gas_used, 888_888);

        // 5. `remove_block` on a fresh packed chunk removes target while preserving siblings and invalidating caches.
        let (store2, blocks2) = seed_packed_chunk_store().await;
        let target = &blocks2[74]; // block 75
        let sibling = &blocks2[75]; // block 76
        assert!(store2.get_block_body(75).await.unwrap().is_some());
        assert!(store2.get_receipt(75, 0).await.unwrap().is_some());
        store2.remove_block(75).await.unwrap();
        assert_eq!(
            store2.get_block_body_by_hash(target.hash()).await.unwrap(),
            None
        );
        assert_eq!(
            store2.get_receipts_for_block(&target.hash()).await.unwrap(),
            Vec::new()
        );
        assert_eq!(
            store2.get_block_body(76).await.unwrap(),
            Some(sibling.body.clone())
        );
        assert_eq!(
            store2
                .get_receipt(76, 0)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(76 * 21_000)
        );

        // 6. Batch `add_backfilled_blocks` touching multiple blocks in the same packed chunk
        //    unpacks once without overwriting newly staged writes and preserves untouched siblings.
        let (store3, blocks3) = seed_packed_chunk_store().await;
        let bf70 = &blocks3[69];
        let bf71 = &blocks3[70];
        let bf72 = &blocks3[71];
        assert!(store3.get_block_body(70).await.unwrap().is_some());
        let new_body_70 = BlockBody {
            transactions: vec![tx_with_nonce(111_111)],
            ..Default::default()
        };
        let new_body_71 = BlockBody {
            transactions: vec![tx_with_nonce(222_222)],
            ..Default::default()
        };
        store3
            .add_backfilled_blocks(
                vec![
                    BackfilledBlock {
                        header: bf70.header.clone(),
                        body: new_body_70.clone(),
                        receipts: vec![receipt_with_gas(111_000)],
                        index_transactions: false,
                    },
                    BackfilledBlock {
                        header: bf71.header.clone(),
                        body: new_body_71.clone(),
                        receipts: vec![receipt_with_gas(222_000)],
                        index_transactions: false,
                    },
                ],
                70,
            )
            .await
            .unwrap();
        assert_eq!(store3.get_block_body(70).await.unwrap(), Some(new_body_70));
        assert_eq!(store3.get_block_body(71).await.unwrap(), Some(new_body_71));
        assert_eq!(
            store3.get_block_body(72).await.unwrap(),
            Some(bf72.body.clone())
        );
        assert_eq!(
            store3
                .get_receipt(70, 0)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(111_000)
        );
        assert_eq!(
            store3
                .get_receipt(71, 0)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(222_000)
        );
        assert_eq!(
            store3
                .get_receipt(72, 0)
                .await
                .unwrap()
                .map(|r| r.cumulative_gas_used),
            Some(72 * 21_000)
        );

        // 7. Regression: `add_receipts` on a block with a lexicographically smaller hash MUST NOT
        //    delete legacy `RECEIPTS_V2` rows belonging to blocks with greater hashes!
        let store4 = Store::new("memory-prefix-bound", EngineType::InMemory).unwrap();
        let hash_low = H256::from_low_u64_be(0x10);
        let hash_high = H256::from_low_u64_be(0x20);
        store4
            .add_receipts(hash_high, vec![receipt_with_gas(42_000)])
            .await
            .unwrap();
        store4.add_receipts(hash_low, vec![]).await.unwrap();
        let kept = store4.get_receipts_for_block(&hash_high).await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].cumulative_gas_used, 42_000);
    }

    #[test]
    fn packed_chunk_cache_generation_blocks_stale_fill() {
        let cache = PackedChunkCache::default();
        let chunk_id = 7u64;
        // Reader captures generation before a writer commits and invalidates the chunk.
        let gen_before = cache.generation();
        cache.invalidate(chunk_id);
        // Delayed reader attempt to insert stale bytes fetched before invalidation MUST be ignored.
        cache.insert_if_generation(chunk_id, Arc::new(vec![0xAA; 16]), gen_before);
        assert!(
            cache.get(chunk_id).is_none(),
            "stale fill after writer invalidation must never populate the cache"
        );
        // A fresh read capturing the post-invalidation generation populates normally.
        let gen_fresh = cache.generation();
        cache.insert_if_generation(chunk_id, Arc::new(vec![0xBB; 16]), gen_fresh);
        assert_eq!(
            cache.get(chunk_id).as_deref().map(Vec::as_slice),
            Some(&[0xBB; 16][..])
        );
    }

    #[test]
    fn visit_packed_receipts_stops_lazily_on_break() {
        use crate::{EngineType, Store};
        use ethrex_common::types::TxType;

        // Construct a RECEIPTS_V3 payload with 3 receipts where receipt #2 has intentionally
        // invalid RLP bytes. A visitor that breaks after receipt #0 MUST succeed without ever
        // decoding receipt #1 or #2.
        let r0 = Receipt::new(TxType::Legacy, true, 21_000, Vec::new()).encode_storage();
        let r1 = Receipt::new(TxType::Legacy, true, 42_000, Vec::new()).encode_storage();
        let corrupt_r2 = vec![0xFFu8; 8];
        let mut payload = Vec::new();
        payload.push(PACKED_RECEIPTS_VERSION);
        payload.extend_from_slice(&3u32.to_be_bytes());
        for frame in [&r0, &r1, &corrupt_r2] {
            payload.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes());
            payload.extend_from_slice(frame);
        }

        let store = Store::new("memory-lazy-visit", EngineType::InMemory).unwrap();
        let block_hash = H256::from_low_u64_be(0x777);
        {
            let mut txn = store.backend_arc().begin_write().unwrap();
            txn.put(RECEIPTS_V3, block_hash.as_bytes(), &payload)
                .unwrap();
            txn.commit().unwrap();
        }
        let read = store.backend_arc().begin_read().unwrap();

        let mut seen = Vec::new();
        let served =
            visit_packed_receipts_from_disk(read.as_ref(), block_hash, None, 0, None, |receipt| {
                seen.push(receipt.cumulative_gas_used);
                std::ops::ControlFlow::Break(())
            })
            .expect("lazy visitor must stop before decoding later receipts");
        assert!(served);
        assert_eq!(seen, vec![21_000]);

        // Visiting past receipt #1 without breaking must still decode and reject receipt #2.
        let err = visit_packed_receipts_from_disk(read.as_ref(), block_hash, None, 0, None, |_| {
            std::ops::ControlFlow::Continue(())
        });
        assert!(
            err.is_err(),
            "full traversal must decode and reject receipt #2"
        );
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn packed_history_concurrent_sibling_updates_and_removal_survive_reopen() {
        use crate::{BackfilledBlock, EngineType, Store};
        use ethrex_common::types::{BlockHeader, LegacyTransaction, Transaction, TxType};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap().to_string();

        let tx_with_nonce = |nonce: u64| {
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce,
                ..Default::default()
            })
        };
        let receipt_with_gas = |gas: u64| Receipt::new(TxType::Legacy, true, gas, Vec::new());

        let make_block = |number: u64| {
            let header = BlockHeader {
                number,
                gas_used: number * 21_000,
                ..Default::default()
            };
            let body = BlockBody {
                transactions: vec![tx_with_nonce(number)],
                ..Default::default()
            };
            let receipts = vec![receipt_with_gas(number * 21_000)];
            BackfilledBlock {
                header,
                body,
                receipts,
                index_transactions: false,
            }
        };

        let blocks: Vec<BackfilledBlock> = (64u64..=127u64).map(make_block).collect();
        let hashes: Vec<H256> = blocks.iter().map(|b| b.header.hash()).collect();
        let expected_orig_bodies: Vec<BlockBody> = blocks.iter().map(|b| b.body.clone()).collect();

        let new_bodies: Vec<(u64, H256, BlockBody)> = (65u64..=72u64)
            .map(|n| {
                (
                    n,
                    hashes[(n - 64) as usize],
                    BlockBody {
                        transactions: vec![tx_with_nonce(100_000 + n)],
                        ..Default::default()
                    },
                )
            })
            .collect();
        let removed_num = 73u64;

        {
            let store = Store::new(&path, EngineType::RocksDB).unwrap();
            // Seed chunk 1 (blocks 64..=127) directly into `BODIES_V2` with zero per-block
            // `BODIES` rows so every concurrent writer races on unpacking chunk 1.
            {
                let mut tx = store.backend_arc().begin_write().unwrap();
                let mut body_entries: Vec<(BlockNumber, BlockHash, Vec<u8>)> = Vec::new();
                for block in &blocks {
                    let hash = block.header.hash();
                    let number = block.header.number;
                    let hash_key = hash.encode_to_vec();
                    tx.put(HEADERS, &hash_key, &block.header.encode_to_vec())
                        .unwrap();
                    tx.put(BLOCK_NUMBERS, &hash_key, &number.to_le_bytes())
                        .unwrap();
                    tx.put(
                        CANONICAL_BLOCK_HASHES,
                        number.to_le_bytes().as_slice(),
                        &hash_key,
                    )
                    .unwrap();
                    body_entries.push((
                        number,
                        hash,
                        crate::rlp::BlockBodyRLP::from(block.body.clone()).into_vec(),
                    ));
                }
                let body_refs: Vec<(BlockNumber, BlockHash, &[u8])> = body_entries
                    .iter()
                    .map(|(n, h, b)| (*n, *h, b.as_slice()))
                    .collect();
                stage_chunks(tx.as_mut(), BODIES_V2, body_refs).unwrap();
                tx.commit().unwrap();
            }

            // Concurrently update 8 siblings in the same packed chunk AND remove sibling 73.
            let mut handles = Vec::new();
            for (n, hash, body) in new_bodies.clone() {
                let s = store.clone();
                handles.push(tokio::spawn(async move {
                    s.add_block_body(hash, body).await.unwrap();
                    n
                }));
            }
            {
                let s = store.clone();
                handles.push(tokio::spawn(async move {
                    s.remove_block(removed_num).await.unwrap();
                    removed_num
                }));
            }
            for h in handles {
                h.await.unwrap();
            }
        }

        // Reopen from disk to guarantee every concurrent sibling update and removal persisted.
        let reopened = Store::new(&path, EngineType::RocksDB).unwrap();
        for (n, _hash, expected_body) in &new_bodies {
            assert_eq!(
                reopened.get_block_body(*n).await.unwrap().as_ref(),
                Some(expected_body),
                "sibling block {n} update lost after concurrent unpack + reopen"
            );
        }
        assert_eq!(
            reopened.get_block_body(removed_num).await.unwrap(),
            None,
            "removed sibling block must stay deleted after reopen"
        );
        for n in [64u64, 74, 100, 127] {
            let expected = &expected_orig_bodies[(n - 64) as usize];
            assert_eq!(
                reopened.get_block_body(n).await.unwrap().as_ref(),
                Some(expected),
                "untouched sibling block {n} corrupted after concurrent unpack + reopen"
            );
        }
    }

    #[cfg(feature = "rocksdb")]
    #[tokio::test]
    async fn replay_backed_receipt_updates_agree_across_all_readers_including_empty() {
        use crate::{EngineType, Store};
        use ethrex_common::types::{BlockHeader, LegacyTransaction, Transaction, TxType};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let store = Store::new(&path, EngineType::RocksDB).unwrap();

        let header = BlockHeader {
            number: 5,
            gas_used: 42_000,
            ..Default::default()
        };
        let hash = header.hash();
        let body = BlockBody {
            transactions: vec![Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 5,
                ..Default::default()
            })],
            ..Default::default()
        };
        let orig_r0 = Receipt::new(TxType::Legacy, true, 21_000, Vec::new());
        let orig_r1 = Receipt::new(TxType::Legacy, true, 42_000, Vec::new());

        // Populate a genuine `FULLSYNC_REPLAY`-backed pre-Merge block (no BODIES / RECEIPTS_V3).
        {
            let encoded_receipts =
                encode_block_receipts(&[orig_r0.clone(), orig_r1.clone()]).unwrap();
            let replay_val = crate::chain_history::encode_replay_row(
                &body.encode_to_vec(),
                encoded_receipts.as_deref(),
            )
            .unwrap();
            let mut txn = store.backend_arc().begin_write().unwrap();
            let hash_key = hash.encode_to_vec();
            txn.put(HEADERS, &hash_key, &header.encode_to_vec())
                .unwrap();
            txn.put(BLOCK_NUMBERS, &hash_key, &5u64.to_le_bytes())
                .unwrap();
            txn.put(CANONICAL_BLOCK_HASHES, &5u64.to_le_bytes(), &hash_key)
                .unwrap();
            txn.put(
                FULLSYNC_REPLAY,
                &crate::chain_history::replay_key(5, hash),
                &replay_val,
            )
            .unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(store.get_block_body(5).await.unwrap(), Some(body.clone()));
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![orig_r0.clone(), orig_r1.clone()]
        );

        // First mutate via `add_receipt` directly against the `FULLSYNC_REPLAY`-backed block:
        // index 1 is updated while index 0 is preserved from replay.
        let r1_override = Receipt::new(TxType::Legacy, true, 55_000, Vec::new());
        store
            .add_receipt(hash, 1, r1_override.clone())
            .await
            .unwrap();
        assert_eq!(
            store.get_receipt(5, 0).await.unwrap(),
            Some(orig_r0.clone())
        );
        assert_eq!(
            store.get_receipt(5, 1).await.unwrap(),
            Some(r1_override.clone())
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![orig_r0.clone(), r1_override.clone()]
        );

        // Replace via `add_receipts` with a single new receipt -> all 3 readers MUST agree.
        let r_new = Receipt::new(TxType::Legacy, true, 99_000, Vec::new());
        store.add_receipts(hash, vec![r_new.clone()]).await.unwrap();
        assert_eq!(store.get_receipt(5, 0).await.unwrap(), Some(r_new.clone()));
        assert_eq!(store.get_receipt(5, 1).await.unwrap(), None);
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![r_new.clone()]
        );
        let mut visited = Vec::new();
        store
            .visit_receipts_for_block_from_index_sync(&hash, 0, |r| {
                visited.push(r);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(visited, vec![r_new.clone()]);
        assert_eq!(store.get_block_body(5).await.unwrap(), Some(body.clone()));

        // Append via `add_receipt` at index 1 -> all 3 readers MUST agree.
        let r_second = Receipt::new(TxType::Legacy, true, 120_000, Vec::new());
        store.add_receipt(hash, 1, r_second.clone()).await.unwrap();
        assert_eq!(store.get_receipt(5, 0).await.unwrap(), Some(r_new.clone()));
        assert_eq!(
            store.get_receipt(5, 1).await.unwrap(),
            Some(r_second.clone())
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![r_new.clone(), r_second.clone()]
        );

        // Replace with an EMPTY receipt list -> MUST shadow replay receipts while preserving body.
        store.add_receipts(hash, vec![]).await.unwrap();
        assert_eq!(store.get_receipt(5, 0).await.unwrap(), None);
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            Vec::<Receipt>::new()
        );
        visited.clear();
        store
            .visit_receipts_for_block_from_index_sync(&hash, 0, |r| {
                visited.push(r);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        assert!(visited.is_empty());
        assert_eq!(store.get_block_body(5).await.unwrap(), Some(body.clone()));

        // Sparse index write (`index = 2` past current empty dense length) -> materializes
        // RECEIPTS_V2 and shadows `FULLSYNC_REPLAY` consistently across indexed, bulk, and visitor
        // readers (and subsequent dense edits do not resurrect replay receipts!).
        let r_sparse = Receipt::new(TxType::Legacy, true, 333_000, Vec::new());
        store.add_receipt(hash, 2, r_sparse.clone()).await.unwrap();
        assert_eq!(store.get_receipt(5, 0).await.unwrap(), None);
        assert_eq!(
            store.get_receipt(5, 2).await.unwrap(),
            Some(r_sparse.clone())
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![r_sparse.clone()]
        );
        visited.clear();
        store
            .visit_receipts_for_block_from_index_sync(&hash, 0, |r| {
                visited.push(r);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(visited, vec![r_sparse.clone()]);
        // A follow-up `add_receipt(hash, 0, r_zero)` on the V2-backed block preserves index 2.
        let r_zero = Receipt::new(TxType::Legacy, true, 11_000, Vec::new());
        store.add_receipt(hash, 0, r_zero.clone()).await.unwrap();
        assert_eq!(store.get_receipt(5, 0).await.unwrap(), Some(r_zero.clone()));
        assert_eq!(
            store.get_receipt(5, 2).await.unwrap(),
            Some(r_sparse.clone())
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            vec![r_zero, r_sparse]
        );
        assert_eq!(store.get_block_body(5).await.unwrap(), Some(body));
    }
}
