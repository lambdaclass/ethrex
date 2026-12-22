//! Checkpoint installation and cross-store history/trie import helpers.

#![allow(dead_code)]

use std::{
    collections::{HashMap, hash_map::Entry},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ethrex_common::{
    H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{
        AccountState, BlockHash, BlockHeader, BlockNumber, Code, Receipt, compute_receipts_root,
        validate_block_body,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_trie::{
    Nibbles, Node, NodeRef, Trie, TrieDB, TrieError,
    node::{BranchNode, ExtensionNode, LeafNode},
};
use rayon::prelude::*;

use crate::{
    api::{
        SortedFileWriter, StorageBackend, StorageReadView, StorageWriteBatch,
        tables::{
            ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES,
            BLOCK_NUMBERS, BODIES, BODIES_V2, CANONICAL_BLOCK_HASHES, HEADERS, PACKED_CHUNK_BLOCKS,
            RECEIPTS_V2, RECEIPTS_V3, RECEIPTS_V4, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
            TRANSACTION_LOCATIONS,
        },
    },
    archive_support::CheckpointCounts,
    error::StoreError,
    layering::{account_leaf_key, apply_prefix, prefixed_storage_leaf_key},
    packed_history::{
        PackedChunk, PackedChunkCache, check_packed_receipts, decode_tx_locations,
        encode_block_receipts, encode_tx_location_operand, packed_chunk_place, read_packed_entry,
    },
    rlp::BlockBodyRLP,
    store::{Store, encode_code},
    trie::{BackendTrieDB, classify_trie_key},
};

/// A snapshot of the main database as it is on disk (see [`Store::disk_snapshot`]).
pub struct DiskSnapshot {
    pub view: Arc<dyn StorageReadView>,
    /// The block whose post-state the snapshot's tries and flat key-values hold, if recorded.
    pub edge_block: Option<BlockNumber>,
    /// That block's hash, once a commit has recorded it.
    pub edge_hash: Option<BlockHash>,
    /// Whether the flat key-values cover the whole state.
    pub flat_state_complete: bool,
}

/// Rows a checkpoint install queues before writing them.
const CHECKPOINT_WRITE_BATCH: usize = 50_000;

/// Blocks one task of a history import copies (see [`import_history`]), read with one
/// batched read per table and written in one write: what a few hundred megabytes of a busy
/// chain's bodies and receipts take.
const IMPORT_BLOCK_CHUNK: u64 = 1024;

/// Most threads a history or trie-node import copies on.
const MAX_IMPORT_THREADS: usize = 8;

/// Where tables keyed by a hash split for an import: sixteen ranges of the first byte.
const HASH_KEY_SHARD_BOUNDARIES: [u8; 15] = [
    0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0, 0xe0, 0xf0,
];

/// Where the trie node tables split for an import: their keys are paths of nibbles, so the
/// first byte is one of sixteen.
pub(crate) const NIBBLE_KEY_SHARD_BOUNDARIES: [u8; 15] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

/// The key ranges a table splits into at `boundaries`, ascending first bytes: the `i`-th
/// runs from the `i`-th boundary (the table's start for the first range) up to the next one
/// (the table's end for the last), as the key to seek and the first byte that ends it. Every
/// key, the empty one included, is in exactly one range.
pub(crate) fn first_byte_shards(boundaries: &[u8]) -> Vec<(Vec<u8>, Option<u8>)> {
    let mut shards = Vec::with_capacity(boundaries.len() + 1);
    let mut start = Vec::new();
    for &boundary in boundaries {
        shards.push((start, Some(boundary)));
        start = vec![boundary];
    }
    shards.push((start, None));
    shards
}

/// Whether `key`, reached by seeking a range's start, is still before the range's `end` (see
/// [`first_byte_shards`]).
fn in_shard(key: &[u8], end: Option<u8>) -> bool {
    end.is_none_or(|end| key.first().is_none_or(|first| *first < end))
}

/// Runs `run` for every task from `0` to `count`, on up to [`MAX_IMPORT_THREADS`] threads
/// that take the next task as they finish one, and returns the results in task order. The
/// first error stops the threads from taking more tasks, and is returned.
pub(crate) fn run_import_tasks<T: Send>(
    count: usize,
    run: impl Fn(usize) -> Result<T, StoreError> + Sync,
) -> Result<Vec<T>, StoreError> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |threads| threads.get())
        .clamp(1, MAX_IMPORT_THREADS)
        .min(count.max(1));
    let next = AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let finished: Vec<Result<Vec<(usize, T)>, StoreError>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            return Ok(done);
                        }
                        let task = next.fetch_add(1, Ordering::Relaxed);
                        if task >= count {
                            return Ok(done);
                        }
                        match run(task) {
                            Ok(result) => done.push((task, result)),
                            Err(error) => {
                                failed.store(true, Ordering::Relaxed);
                                return Err(error);
                            }
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker.join().unwrap_or_else(|_| {
                    Err(StoreError::Custom("an import thread panicked".to_string()))
                })
            })
            .collect()
    });
    let mut results = Vec::with_capacity(count);
    for worker in finished {
        results.extend(worker?);
    }
    results.sort_unstable_by_key(|(task, _)| *task);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

/// Writes `rows` to `table` of `backend` in one write.
fn put_rows_to(
    backend: &dyn StorageBackend,
    table: &'static str,
    rows: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), StoreError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = backend.begin_write()?;
    tx.put_batch(table, rows)?;
    tx.commit()
}

/// One part of a history import (see [`import_history`]).
enum ImportTask {
    /// Every row of a code table.
    Codes(&'static str),
    /// The blocks from the first number to the second, their receipts and canonical hashes.
    Blocks(BlockNumber, BlockNumber),
    /// The transaction locations of the blocks from `indexed_from` on, in one key range of
    /// the source's index (see [`first_byte_shards`]).
    Locations(usize),
    /// The transaction locations of the blocks from the first number to the second, which
    /// the source may have left out of its index: taken from their bodies.
    BodyLocations(BlockNumber, BlockNumber),
}

/// Copies into `target` the blocks `source` holds from `first` to `last`, as
/// [`Store::import_history_from`] describes, and returns how many blocks and codes it copied.
///
/// What lands in `target` is what writing each block (see [`write_block_data`]) and its
/// receipts (see [`Store::add_receipts`]) again, with the source's canonical hashes, lands:
/// - headers, bodies and canonical hashes are the rows the source holds for those blocks,
///   which their writes would write again byte for byte; block numbers are written as such a
///   write writes them; a packed body row the source holds for 64 of those blocks is copied
///   whole where `target` holds none, and the bodies of any other packed row the source
///   holds go to rows of their own (see [`copy_packed_chunks`]);
/// - a block's packed receipts row is copied as it is, once its lengths are checked; a block
///   stored one row per receipt has those rows read and packed, as adding them again does; a
///   [`RECEIPTS_V4`] row the source holds for 64 of those blocks is copied whole, likewise
///   checked, where `target` holds none, and the entries of any other such row go to rows
///   of their own, but those of blocks without receipts, which need none;
/// - each location the source's index holds for a block in the range is merged in as the
///   block's write merges it, with the block number and index alone. From
///   `unindexed_below` on (the source's transaction index floor, under which backfill may
///   have left blocks out of the index), every block the source holds is in its index, and
///   a legacy location naming a block that is not the canonical one at its height is left
///   out; below it, the locations are taken from the blocks' bodies, as their writes take
///   them. The source's index holds locations of canonical blocks only, as a store that ran
///   its blocks once does: a location without a block hash cannot tell another block at the
///   same height apart, and readers check every such location against the canonical block
///   anyway;
/// - every code row is copied.
pub(crate) fn import_history(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    first: BlockNumber,
    last: BlockNumber,
    unindexed_below: Option<BlockNumber>,
) -> Result<u64, StoreError> {
    let location_shards = first_byte_shards(&HASH_KEY_SHARD_BOUNDARIES);
    let indexed_from = unindexed_below.map_or(first, |floor| floor.max(first));
    let mut tasks = vec![ImportTask::Codes(ACCOUNT_CODES)];
    if first <= last {
        let mut start = first;
        loop {
            let end = start.saturating_add(IMPORT_BLOCK_CHUNK - 1).min(last);
            tasks.push(ImportTask::Blocks(start, end));
            if end == last {
                break;
            }
            start = end + 1;
        }
        if indexed_from <= last {
            tasks.extend((0..location_shards.len()).map(ImportTask::Locations));
        }
        if indexed_from > first {
            tasks.push(ImportTask::BodyLocations(
                first,
                indexed_from.saturating_sub(1).min(last),
            ));
        }
    }
    let copied = run_import_tasks(tasks.len(), |task| match tasks.get(task) {
        Some(ImportTask::Codes(table)) => copy_code_table(target, source, table),
        Some(ImportTask::Blocks(start, end)) => copy_block_run(target, source, *start, *end),
        Some(ImportTask::Locations(shard)) => {
            let Some((start, end)) = location_shards.get(*shard) else {
                return Ok(0);
            };
            copy_tx_locations(target, source, indexed_from, last, start, *end).map(|()| 0)
        }
        Some(ImportTask::BodyLocations(start, end)) => {
            copy_body_tx_locations(target, source, *start, *end).map(|()| 0)
        }
        None => Ok(0),
    })?;
    Ok(copied.into_iter().sum())
}

/// Cryptographically verifies every canonical block in `first..=last` held by `source` BEFORE
/// any target database mutation occurs:
/// - canonical hash continuity and exact `expected_end_hash` at `last`,
/// - recomputed header hash (`header.compute_block_hash() == canonical_hash`) and `header.number`,
/// - continuous parent-hash linkage (`header[n].parent_hash == canonical_hash[n - 1]`),
/// - canonical body commitment validation (`transactions_root`, `ommers_hash`, `withdrawals_root`),
/// - complete receipts (`receipts.len() == body.transactions.len()`) and recomputed `receipts_root`,
/// - transaction location presence for every block at or above `unindexed_below`.
pub(crate) fn verify_history_range(
    source: &dyn StorageBackend,
    first: BlockNumber,
    last: BlockNumber,
    expected_end_hash: BlockHash,
    unindexed_below: Option<BlockNumber>,
) -> Result<(), StoreError> {
    verify_history_range_checked(
        source,
        first,
        last,
        expected_end_hash,
        None,
        unindexed_below,
    )
}

/// Like [`verify_history_range`], additionally verifying `header[first].parent_hash` against
/// `expected_first_parent` when provided (used for non-genesis era seam continuity).
pub(crate) fn verify_history_range_checked(
    source: &dyn StorageBackend,
    first: BlockNumber,
    last: BlockNumber,
    expected_end_hash: BlockHash,
    expected_first_parent: Option<BlockHash>,
    unindexed_below: Option<BlockNumber>,
) -> Result<(), StoreError> {
    if first > last {
        return Err(StoreError::Custom(format!(
            "invalid history verification range {first}..={last}"
        )));
    }
    let read = source.begin_read()?;
    let total_blocks = usize::try_from(last - first + 1).map_err(|_| {
        StoreError::Custom(format!("history range {first}..={last} overflows usize"))
    })?;
    let mut hashes = Vec::with_capacity(total_blocks);
    let mut start = first;
    while start <= last {
        let end = start.saturating_add(IMPORT_BLOCK_CHUNK - 1).min(last);
        let num_keys: Vec<[u8; 8]> = (start..=end).map(|n| n.to_le_bytes()).collect();
        let num_refs: Vec<&[u8]> = num_keys.iter().map(|k| k.as_slice()).collect();
        for (offset, hash_res) in read
            .multi_get(CANONICAL_BLOCK_HASHES, &num_refs)
            .into_iter()
            .enumerate()
        {
            let number = start + offset as u64;
            let bytes = hash_res?.ok_or_else(|| source_lacks(number))?;
            hashes.push(BlockHash::decode(&bytes)?);
        }
        if end == last {
            break;
        }
        start = end + 1;
    }
    let actual_end_hash = *hashes.last().ok_or_else(|| source_lacks(last))?;
    if actual_end_hash != expected_end_hash {
        return Err(StoreError::Custom(format!(
            "backfill canonical hash at block {last} is {actual_end_hash:#x}, expected {expected_end_hash:#x}"
        )));
    }

    let mut chunks = Vec::new();
    let mut c_start = first;
    while c_start <= last {
        let c_end = c_start.saturating_add(IMPORT_BLOCK_CHUNK - 1).min(last);
        chunks.push((c_start, c_end));
        if c_end == last {
            break;
        }
        c_start = c_end + 1;
    }
    let indexed_from = unindexed_below.map_or(first, |floor| floor.max(first));
    let hashes_ref = hashes.as_slice();
    run_import_tasks(chunks.len(), |task_idx| {
        let (chunk_first, chunk_last) = chunks[task_idx];
        verify_block_run(
            source,
            first,
            chunk_first,
            chunk_last,
            hashes_ref,
            expected_first_parent,
            indexed_from,
        )
    })?;
    Ok(())
}

fn verify_block_run(
    source: &dyn StorageBackend,
    range_first: BlockNumber,
    first: BlockNumber,
    last: BlockNumber,
    all_hashes: &[BlockHash],
    expected_first_parent: Option<BlockHash>,
    indexed_from: BlockNumber,
) -> Result<(), StoreError> {
    let read = source.begin_read()?;
    let count = usize::try_from(last - first + 1)
        .map_err(|_| StoreError::Custom(format!("chunk {first}..={last} overflows usize")))?;
    let base_idx = usize::try_from(first - range_first).unwrap_or(0);
    let chunk_hashes = &all_hashes[base_idx..base_idx + count];
    let hash_keys: Vec<Vec<u8>> = chunk_hashes.iter().map(|h| h.encode_to_vec()).collect();
    let hash_key_refs: Vec<&[u8]> = hash_keys.iter().map(|k| k.as_slice()).collect();
    let header_rows = read.multi_get(HEADERS, &hash_key_refs);
    let body_rows = read.multi_get(BODIES, &hash_key_refs);
    let bodies_cache = PackedChunkCache::default();
    let receipts_cache = PackedChunkCache::default();

    for (offset, ((hash, header_res), body_res)) in chunk_hashes
        .iter()
        .zip(header_rows)
        .zip(body_rows)
        .enumerate()
    {
        let number = first + offset as u64;
        let raw_header = header_res?.ok_or_else(|| source_lacks(number))?;
        let header = BlockHeader::decode(&raw_header)?;
        if header.number != number {
            return Err(StoreError::Custom(format!(
                "backfill header number mismatch at canonical block {number}: header claims {}",
                header.number
            )));
        }
        let recomputed_hash = header.compute_block_hash(&NativeCrypto);
        if recomputed_hash != *hash {
            return Err(StoreError::Custom(format!(
                "backfill header hash mismatch at block {number}: recomputed {recomputed_hash:#x} != canonical {hash:#x}"
            )));
        }
        if number > range_first {
            let expected_parent = all_hashes[base_idx + offset - 1];
            if header.parent_hash != expected_parent {
                return Err(StoreError::Custom(format!(
                    "backfill broken parent chain at block {number}: parent_hash {:#x} != canonical block {} hash {expected_parent:#x}",
                    header.parent_hash,
                    number - 1
                )));
            }
        } else if let Some(expected_parent) = expected_first_parent
            && header.parent_hash != expected_parent
        {
            return Err(StoreError::Custom(format!(
                "era seam broken parent chain at block {number}: parent_hash {:#x} != expected seam hash {expected_parent:#x}",
                header.parent_hash
            )));
        }

        // Follow the unified body read precedence (`BODIES_V2 > BODIES > FULLSYNC_REPLAY`) so
        // verification checks the exact representation served on reads and copied on import.
        let raw_body = match read_packed_entry(
            read.as_ref(),
            BODIES_V2,
            *hash,
            Some(number),
            Some(&bodies_cache),
        )? {
            Some(packed_body) => packed_body,
            None => match body_res? {
                Some(b) => b,
                None => crate::packed_history::read_block_body_bytes(
                    read.as_ref(),
                    *hash,
                    Some(number),
                    Some(&bodies_cache),
                )?
                .ok_or_else(|| source_lacks(number))?,
            },
        };
        let body = BlockBodyRLP::from_bytes(raw_body).to()?;
        validate_block_body(&header, &body, &NativeCrypto).map_err(|err| {
            StoreError::Custom(format!(
                "backfill block {number} ({hash:#x}) body failed header commitment check: {err}"
            ))
        })?;

        let receipts = match crate::packed_history::read_block_receipts_from_disk(
            read.as_ref(),
            *hash,
            Some(number),
            0,
            None,
            Some(&receipts_cache),
        )? {
            Some(receipts) => receipts,
            None => {
                let v2_rows = receipts_per_row_indexed(read.as_ref(), hash)?;
                if !v2_rows.is_empty() {
                    let is_dense = v2_rows
                        .iter()
                        .enumerate()
                        .all(|(pos, (idx, _, _))| *idx == pos as u64);
                    if !is_dense {
                        return Err(StoreError::Custom(format!(
                            "backfill block {number} ({hash:#x}) has sparse/non-contiguous RECEIPTS_V2 rows"
                        )));
                    }
                    v2_rows
                        .iter()
                        .map(|(_, _, raw)| Receipt::decode_storage(raw))
                        .collect::<Result<Vec<_>, _>>()?
                } else if body.transactions.is_empty() {
                    Vec::new()
                } else {
                    return Err(StoreError::Custom(format!(
                        "backfill block {number} ({hash:#x}) has {} transactions but is missing receipts",
                        body.transactions.len()
                    )));
                }
            }
        };
        if receipts.len() != body.transactions.len() {
            return Err(StoreError::Custom(format!(
                "backfill block {number} ({hash:#x}) receipt count {} != transaction count {}",
                receipts.len(),
                body.transactions.len()
            )));
        }
        let computed_receipts_root = compute_receipts_root(&receipts, &NativeCrypto);
        if computed_receipts_root != header.receipts_root {
            return Err(StoreError::Custom(format!(
                "backfill block {number} ({hash:#x}) receipts_root mismatch: computed {computed_receipts_root:#x} != header {:#x}",
                header.receipts_root
            )));
        }

        if number >= indexed_from && !body.transactions.is_empty() {
            for (tx_idx, tx) in body.transactions.iter().enumerate() {
                let tx_hash = tx.hash(&NativeCrypto);
                let Some(raw_locs) = read.get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())? else {
                    return Err(StoreError::Custom(format!(
                        "backfill block {number} ({hash:#x}) tx #{tx_idx} ({tx_hash:#x}) missing from TRANSACTION_LOCATIONS"
                    )));
                };
                let locs = decode_tx_locations(&raw_locs)?;
                let found = locs.iter().any(|loc| {
                    loc.block_number == number
                        && loc.index == tx_idx as u64
                        && loc.block_hash.is_none_or(|h| h == *hash)
                });
                if !found {
                    return Err(StoreError::Custom(format!(
                        "backfill block {number} ({hash:#x}) tx #{tx_idx} ({tx_hash:#x}) location entry does not match canonical block"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The error for a block `source` was to hold and does not.
fn source_lacks(number: BlockNumber) -> StoreError {
    StoreError::Custom(format!("the source lacks block {number}"))
}

/// Copies every verified bytecode from `source` (both `CodeSlab` and legacy RocksDB
/// `ACCOUNT_CODES`) into `target` along with its exact `ACCOUNT_CODE_METADATA` length, rejecting
/// any corrupt or conflicting legacy bytecode whose Keccak-256 does not match its key.
fn copy_code_table(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    table: &'static str,
) -> Result<u64, StoreError> {
    let read = source.begin_read()?;
    let mut copied = 0u64;
    let mut rows = Vec::new();
    let mut meta_rows = Vec::new();
    let mut slab_hashes: std::collections::HashSet<H256> = std::collections::HashSet::new();
    if table == ACCOUNT_CODES {
        let target_code_slab = target.put_raw_codes_to_code_slab(&[])?;
        let mut raw_batch: Vec<(H256, Vec<u8>)> = Vec::new();
        read.visit_code_slab_codes(&mut |code_hash, raw_code| {
            slab_hashes.insert(code_hash);
            copied += 1;
            if target_code_slab {
                raw_batch.push((code_hash, raw_code.to_vec()));
                if raw_batch.len() >= CHECKPOINT_WRITE_BATCH {
                    let refs: Vec<(H256, &[u8])> =
                        raw_batch.iter().map(|(h, c)| (*h, c.as_slice())).collect();
                    target.put_raw_codes_to_code_slab(&refs)?;
                    raw_batch.clear();
                }
            } else {
                let jumpdests = Code::compute_jumpdests(raw_code);
                let code = Code::from_parts_unchecked(code_hash, raw_code, jumpdests);
                rows.push((code_hash.as_bytes().to_vec(), encode_code(&code)));
                meta_rows.push((
                    code_hash.as_bytes().to_vec(),
                    (raw_code.len() as u64).to_be_bytes().to_vec(),
                ));
                if rows.len() >= CHECKPOINT_WRITE_BATCH {
                    put_rows_to(target, ACCOUNT_CODES, std::mem::take(&mut rows))?;
                    put_rows_to(
                        target,
                        ACCOUNT_CODE_METADATA,
                        std::mem::take(&mut meta_rows),
                    )?;
                }
            }
            Ok(())
        })?;
        if !raw_batch.is_empty() {
            let refs: Vec<(H256, &[u8])> =
                raw_batch.iter().map(|(h, c)| (*h, c.as_slice())).collect();
            target.put_raw_codes_to_code_slab(&refs)?;
            raw_batch.clear();
        }
        put_rows_to(target, ACCOUNT_CODES, std::mem::take(&mut rows))?;
        put_rows_to(
            target,
            ACCOUNT_CODE_METADATA,
            std::mem::take(&mut meta_rows),
        )?;

        for entry in read.prefix_iterator(ACCOUNT_CODES, &[])? {
            let (key, value) = entry?;
            if key.len() != 32 {
                return Err(StoreError::Custom(format!(
                    "malformed ACCOUNT_CODES key length {}",
                    key.len()
                )));
            }
            let key_hash = H256::from_slice(&key);
            let (raw_code, _) = ethrex_rlp::decode::decode_bytes(&value)?;
            let raw_len = raw_code.len() as u64;
            let actual_hash = ethrex_common::utils::keccak(raw_code);
            if actual_hash != key_hash {
                return Err(StoreError::Custom(format!(
                    "corrupt legacy ACCOUNT_CODES row for {key_hash:#x}: keccak mismatch {actual_hash:#x}"
                )));
            }
            if slab_hashes.contains(&key_hash) {
                continue;
            }
            copied += 1;
            if target_code_slab {
                raw_batch.push((key_hash, raw_code.to_vec()));
                if raw_batch.len() >= CHECKPOINT_WRITE_BATCH {
                    let refs: Vec<(H256, &[u8])> =
                        raw_batch.iter().map(|(h, c)| (*h, c.as_slice())).collect();
                    target.put_raw_codes_to_code_slab(&refs)?;
                    raw_batch.clear();
                }
            } else {
                let jumpdests = Code::compute_jumpdests(raw_code);
                let code = Code::from_parts_unchecked(key_hash, raw_code, jumpdests);
                rows.push((key.into_vec(), encode_code(&code)));
                meta_rows.push((key_hash.as_bytes().to_vec(), raw_len.to_be_bytes().to_vec()));
                if rows.len() >= CHECKPOINT_WRITE_BATCH {
                    put_rows_to(target, ACCOUNT_CODES, std::mem::take(&mut rows))?;
                    put_rows_to(
                        target,
                        ACCOUNT_CODE_METADATA,
                        std::mem::take(&mut meta_rows),
                    )?;
                }
            }
        }
        if !raw_batch.is_empty() {
            let refs: Vec<(H256, &[u8])> =
                raw_batch.iter().map(|(h, c)| (*h, c.as_slice())).collect();
            target.put_raw_codes_to_code_slab(&refs)?;
        }
        put_rows_to(target, ACCOUNT_CODES, rows)?;
        put_rows_to(target, ACCOUNT_CODE_METADATA, meta_rows)?;
        return Ok(copied);
    }
    for entry in read.prefix_iterator(table, &[])? {
        let (key, value) = entry?;
        rows.push((key.into_vec(), value.into_vec()));
        copied += 1;
        if rows.len() >= CHECKPOINT_WRITE_BATCH {
            put_rows_to(target, table, std::mem::take(&mut rows))?;
        }
    }
    put_rows_to(target, table, rows)?;
    Ok(copied)
}

/// Copies the canonical blocks `source` holds from `first` to `last` (see
/// [`import_history`]) with one batched read per table and one write, and returns how many
/// it copied.
fn copy_block_run(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    first: BlockNumber,
    last: BlockNumber,
) -> Result<u64, StoreError> {
    let read = source.begin_read()?;
    let numbers: Vec<BlockNumber> = (first..=last).collect();
    let number_keys: Vec<[u8; 8]> = numbers.iter().map(|number| number.to_le_bytes()).collect();
    let number_refs: Vec<&[u8]> = number_keys.iter().map(|key| key.as_slice()).collect();
    let mut hashes = Vec::with_capacity(numbers.len());
    for (number, hash) in numbers
        .iter()
        .zip(read.multi_get(CANONICAL_BLOCK_HASHES, &number_refs))
    {
        let bytes = hash?.ok_or_else(|| source_lacks(*number))?;
        hashes.push(BlockHash::decode(&bytes)?);
    }
    let hash_keys: Vec<Vec<u8>> = hashes.iter().map(|hash| hash.encode_to_vec()).collect();
    let hash_key_refs: Vec<&[u8]> = hash_keys.iter().map(|key| key.as_slice()).collect();
    let receipt_keys: Vec<&[u8]> = hashes.iter().map(|hash| hash.as_bytes()).collect();
    let headers = read.multi_get(HEADERS, &hash_key_refs);
    let headers_raw: Vec<Vec<u8>> = numbers
        .iter()
        .zip(headers)
        .map(|(number, header)| header?.ok_or_else(|| source_lacks(*number)))
        .collect::<Result<Vec<_>, _>>()?;
    let bodies = read.multi_get(BODIES, &hash_key_refs);
    let packed_receipts = read.multi_get(RECEIPTS_V3, &receipt_keys);
    let mut tx = target.begin_write()?;
    let check_packed_body =
        |number: BlockNumber, hash: BlockHash, payload: &[u8]| -> Result<(), StoreError> {
            let idx = usize::try_from(number - first).map_err(|_| {
                StoreError::Custom(format!("packed body index overflow at block {number}"))
            })?;
            let header = BlockHeader::decode(&headers_raw[idx])?;
            let body = BlockBodyRLP::from_bytes(payload.to_vec()).to()?;
            validate_block_body(&header, &body, &NativeCrypto).map_err(|err| {
            StoreError::Custom(format!(
                "packed BODIES_V2 block {number} ({hash:#x}) failed header commitment check: {err}"
            ))
        })
        };
    let copied_body_chunks = copy_packed_chunks(
        target,
        read.as_ref(),
        BODIES_V2,
        first,
        last,
        &hashes,
        tx.as_mut(),
        &check_packed_body,
    )?;
    let copied_receipt_chunks = copy_packed_chunks(
        target,
        read.as_ref(),
        RECEIPTS_V4,
        first,
        last,
        &hashes,
        tx.as_mut(),
        &|_number, _hash, payload| check_packed_receipts(payload),
    )?;
    // Bodies and receipts the source packed in rows not copied whole are read from those
    // rows, each row once.
    let bodies_cache = PackedChunkCache::default();
    let receipts_cache = PackedChunkCache::default();
    let blocks = numbers
        .iter()
        .zip(&hashes)
        .zip(&hash_keys)
        .zip(&headers_raw)
        .zip(bodies)
        .zip(packed_receipts);
    for (((((number, hash), hash_key), header), body), packed) in blocks {
        tx.put(HEADERS, hash_key, header)?;
        let (chunk_index, _) = packed_chunk_place(*number);
        if !copied_body_chunks.contains(&chunk_index) {
            let body = match read_packed_entry(
                read.as_ref(),
                BODIES_V2,
                *hash,
                Some(*number),
                Some(&bodies_cache),
            )? {
                Some(packed_body) => packed_body,
                None => match body? {
                    Some(body) => body,
                    None => crate::packed_history::read_block_body_bytes(
                        read.as_ref(),
                        *hash,
                        Some(*number),
                        Some(&bodies_cache),
                    )?
                    .ok_or_else(|| source_lacks(*number))?,
                },
            };
            // Ensure an existing destination `BODIES_V2` packed chunk does not shadow this legacy
            // write with a mismatched or corrupt payload for the same canonical block hash.
            if let Some(existing_packed) = read_packed_entry(
                target.begin_read()?.as_ref(),
                BODIES_V2,
                *hash,
                Some(*number),
                None,
            )? && existing_packed != body
            {
                return Err(StoreError::Custom(format!(
                    "destination BODIES_V2 already holds a conflicting payload for canonical block \
                     {} ({:#x}); refusing to write a shadowed legacy body",
                    *number, *hash
                )));
            }
            tx.put(BODIES, hash_key, &body)?;
        }
        tx.put(BLOCK_NUMBERS, hash_key, &number.to_le_bytes())?;
        tx.put(CANONICAL_BLOCK_HASHES, &number.to_le_bytes(), hash_key)?;
        if copied_receipt_chunks.contains(&chunk_index) {
            continue;
        }
        // Follow the unified precedence order (`RECEIPTS_V4 > RECEIPTS_V3 > RECEIPTS_V2 > FULLSYNC_REPLAY`).
        // Dense `RECEIPTS_V2` ranges (`0..len`) pack cleanly into `RECEIPTS_V3`; sparse `RECEIPTS_V2`
        // ranges copy raw rows verbatim so their explicit indices are never renumbered.
        let v3_row = packed?;
        let mut wrote_sparse_v2 = false;
        let packed_out = if let Some(v4) = read_packed_entry(
            read.as_ref(),
            RECEIPTS_V4,
            *hash,
            Some(*number),
            Some(&receipts_cache),
        )? {
            (!v4.is_empty()).then_some(v4)
        } else if let Some(v3) = v3_row {
            if v3.is_empty() {
                return Err(StoreError::Custom(format!(
                    "corrupted empty RECEIPTS_V3 row for block {hash:#x}"
                )));
            }
            Some(v3)
        } else {
            let v2_rows = receipts_per_row_indexed(read.as_ref(), hash)?;
            if !v2_rows.is_empty() {
                let is_dense = v2_rows
                    .iter()
                    .enumerate()
                    .all(|(pos, (idx, _, _))| *idx == pos as u64);
                if is_dense {
                    let decoded: Vec<Receipt> = v2_rows
                        .iter()
                        .map(|(_, _, raw)| Receipt::decode_storage(raw))
                        .collect::<Result<_, _>>()?;
                    encode_block_receipts(&decoded)?
                } else {
                    // Remove any stale target `RECEIPTS_V3` row so reader precedence
                    // (`RECEIPTS_V4 > RECEIPTS_V3 > RECEIPTS_V2`) cannot shadow the imported
                    // sparse `RECEIPTS_V2` rows.
                    tx.delete(RECEIPTS_V3, hash.as_bytes())?;
                    for (_, key, raw) in &v2_rows {
                        let _ = Receipt::decode_storage(raw)?;
                        tx.put(RECEIPTS_V2, key, raw)?;
                    }
                    wrote_sparse_v2 = true;
                    None
                }
            } else if let Some(replay_packed) =
                crate::packed_history::read_replay_receipts(read.as_ref(), *hash, Some(*number))?
            {
                (!replay_packed.is_empty()).then_some(replay_packed)
            } else {
                None
            }
        };
        if let Some(packed) = packed_out {
            check_packed_receipts(&packed)?;
            // Ensure an existing destination `RECEIPTS_V4` packed chunk does not shadow this
            // `RECEIPTS_V3` write with a mismatched or corrupt payload for the same canonical block.
            if let Some(existing_v4) = read_packed_entry(
                target.begin_read()?.as_ref(),
                RECEIPTS_V4,
                *hash,
                Some(*number),
                None,
            )? && existing_v4 != packed
            {
                return Err(StoreError::Custom(format!(
                    "destination RECEIPTS_V4 already holds a conflicting payload for canonical \
                     block {} ({:#x}); refusing to write shadowed RECEIPTS_V3",
                    *number, *hash
                )));
            }
            tx.put(RECEIPTS_V3, hash.as_bytes(), &packed)?;
        } else if let Some(existing_v4) = read_packed_entry(
            target.begin_read()?.as_ref(),
            RECEIPTS_V4,
            *hash,
            Some(*number),
            None,
        )? && (wrote_sparse_v2 || !existing_v4.is_empty())
        {
            return Err(StoreError::Custom(format!(
                "destination RECEIPTS_V4 already holds a shadowing entry for canonical block \
                 {} ({:#x}) while importing sparse/empty receipts",
                *number, *hash
            )));
        }
    }
    tx.commit()?;
    Ok(u64::try_from(numbers.len()).unwrap_or(u64::MAX))
}

/// A database row: its key and its value.
pub(crate) type Row = (Vec<u8>, Vec<u8>);
/// Rows for one table, by the table's name.
pub(crate) type TableRows = (&'static str, Vec<Row>);
/// A storage queued to be built: its account's hashed address, and its hashed slots with their
/// encoded values.
type QueuedStorage = (H256, Vec<(H256, Vec<u8>)>);
/// Checks the payload of a block, given by number and hash.
type PackedRowCheck<'a> = &'a dyn Fn(BlockNumber, BlockHash, &[u8]) -> Result<(), StoreError>;

/// The raw `(index, key, encoded_receipt)` rows of block `hash` in [`RECEIPTS_V2`], in index order.
type IndexedReceiptV2Row = (u64, Vec<u8>, Vec<u8>);

fn receipts_per_row_indexed(
    read: &dyn StorageReadView,
    hash: &BlockHash,
) -> Result<Vec<IndexedReceiptV2Row>, StoreError> {
    let prefix = hash.as_bytes();
    let mut rows = Vec::new();
    for entry in read.prefix_iterator(RECEIPTS_V2, prefix)? {
        let (key, value) = entry?;
        if !key.starts_with(prefix) {
            break;
        }
        if key.len() != 40 {
            continue;
        }
        let idx = u64::from_be_bytes(key[32..40].try_into().expect("8-byte receipt index"));
        rows.push((idx, key.to_vec(), value.to_vec()));
    }
    Ok(rows)
}

/// Most canonical hashes [`copy_tx_locations`] keeps at once for checking legacy locations.
const MAX_CANONICAL_HASHES_KEPT: usize = 1 << 16;

/// Merges into `target`'s transaction index the locations of blocks `from` to `to` that
/// `source`'s index holds in the key range from `start` up to `end` (see
/// [`import_history`]).
fn copy_tx_locations(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    from: BlockNumber,
    to: BlockNumber,
    start: &[u8],
    end: Option<u8>,
) -> Result<(), StoreError> {
    let read = source.begin_read()?;
    let mut canonical: HashMap<BlockNumber, Option<BlockHash>> = HashMap::new();
    let mut tx = target.begin_write()?;
    let mut staged = 0usize;
    for entry in read.prefix_iterator(TRANSACTION_LOCATIONS, start)? {
        let (tx_hash, value) = entry?;
        if !in_shard(&tx_hash, end) {
            break;
        }
        for location in decode_tx_locations(&value)? {
            if !(from..=to).contains(&location.block_number) {
                continue;
            }
            if let Some(block_hash) = location.block_hash {
                if canonical.len() >= MAX_CANONICAL_HASHES_KEPT {
                    canonical.clear();
                }
                let canonical_hash = match canonical.entry(location.block_number) {
                    Entry::Occupied(known) => *known.get(),
                    Entry::Vacant(unknown) => *unknown.insert(
                        read.get(CANONICAL_BLOCK_HASHES, &location.block_number.to_le_bytes())?
                            .map(|bytes| BlockHash::decode(&bytes))
                            .transpose()?,
                    ),
                };
                if canonical_hash != Some(block_hash) {
                    continue;
                }
            }
            tx.merge(
                TRANSACTION_LOCATIONS,
                &tx_hash,
                &encode_tx_location_operand(location.block_number, location.index),
            )?;
            staged += 1;
            if staged >= CHECKPOINT_WRITE_BATCH {
                tx.commit()?;
                tx = target.begin_write()?;
                staged = 0;
            }
        }
    }
    tx.commit()
}

/// Stages in `tx` the rows of `table` (a packed table: [`BODIES_V2`], [`RECEIPTS_V4`]) that
/// `read`, the source's view, holds for the full chunks between `first` and `last` whose
/// blocks are all the source's canonical ones (`hashes`, from `first` on), where `target`
/// holds no row, each of their payloads passing `check`, and returns those chunks' indices:
/// they are copied as the rows they are, and no row of their blocks' own is written for them.
#[allow(clippy::too_many_arguments)]
fn copy_packed_chunks(
    target: &dyn StorageBackend,
    read: &dyn StorageReadView,
    table: &'static str,
    first: BlockNumber,
    last: BlockNumber,
    hashes: &[BlockHash],
    tx: &mut dyn StorageWriteBatch,
    check: PackedRowCheck<'_>,
) -> Result<rustc_hash::FxHashSet<u64>, StoreError> {
    let mut copied = rustc_hash::FxHashSet::default();
    let first_chunk = first.div_ceil(PACKED_CHUNK_BLOCKS);
    let end_chunk = last.saturating_add(1) / PACKED_CHUNK_BLOCKS;
    if first_chunk >= end_chunk {
        return Ok(copied);
    }
    let target_read = target.begin_read()?;
    for chunk_index in first_chunk..end_chunk {
        let key = crate::packed_history::packed_chunk_key(chunk_index);
        let Some(row) = read.get(table, &key)? else {
            continue;
        };
        let chunk = PackedChunk::parse(&row)?;
        let start = chunk_index * PACKED_CHUNK_BLOCKS;
        let canonical = chunk.len() as u64 == PACKED_CHUNK_BLOCKS
            && chunk.iter().zip(start..).all(|((packed_hash, _), number)| {
                usize::try_from(number - first)
                    .ok()
                    .and_then(|index| hashes.get(index))
                    == Some(&packed_hash)
            });
        if !canonical || target_read.get_pinned_with(table, &key, &mut |_| {})? {
            continue;
        }
        for ((packed_hash, payload), number) in chunk.iter().zip(start..) {
            check(number, packed_hash, payload)?;
        }
        tx.put(table, &key, &row)?;
        copied.insert(chunk_index);
    }
    Ok(copied)
}

/// Merges into `target`'s transaction index the locations of the canonical blocks `source`
/// holds from `first` to `last`, taken from their bodies, as writing each block merges them.
fn copy_body_tx_locations(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    first: BlockNumber,
    last: BlockNumber,
) -> Result<(), StoreError> {
    let read = source.begin_read()?;
    let mut tx = target.begin_write()?;
    let mut staged = 0usize;
    let chunk_cache = PackedChunkCache::default();
    for number in first..=last {
        let hash = read
            .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())?
            .ok_or_else(|| source_lacks(number))?;
        let hash = BlockHash::decode(&hash)?;
        let body = crate::packed_history::read_block_body_bytes(
            read.as_ref(),
            hash,
            Some(number),
            Some(&chunk_cache),
        )?
        .ok_or_else(|| source_lacks(number))?;
        let body = BlockBodyRLP::from_bytes(body).to()?;
        for (index, transaction) in body.transactions.iter().enumerate() {
            tx.merge(
                TRANSACTION_LOCATIONS,
                transaction.hash(&NativeCrypto).as_bytes(),
                &encode_tx_location_operand(number, index as u64),
            )?;
            staged += 1;
        }
        if staged >= CHECKPOINT_WRITE_BATCH {
            tx.commit()?;
            tx = target.begin_write()?;
            staged = 0;
        }
    }
    tx.commit()
}

/// Copies into `target` the nodes of `table` that `source` holds, with a value, in the key
/// range from `start` up to `end` (see [`first_byte_shards`]), under a key `target` holds
/// no value at, and returns how many it copied.
pub(crate) fn copy_missing_trie_nodes(
    target: &dyn StorageBackend,
    source: &dyn StorageBackend,
    table: &'static str,
    start: &[u8],
    end: Option<u8>,
) -> Result<u64, StoreError> {
    let own_view = target.begin_read()?;
    let source_view = source.begin_read()?;
    // Both ranges are read in key order, side by side: this store's next key not below the
    // source's tells whether it holds that one.
    let mut own = own_view.prefix_iterator(table, start)?;
    let mut own_entry = own.next().transpose()?;
    let mut rows = Vec::new();
    let mut copied = 0u64;
    for entry in source_view.prefix_iterator(table, start)? {
        let (key, value) = entry?;
        if !in_shard(&key, end) {
            break;
        }
        while own_entry
            .as_ref()
            .is_some_and(|(own_key, _)| own_key[..] < key[..])
        {
            own_entry = own.next().transpose()?;
        }
        let held = own_entry
            .as_ref()
            .is_some_and(|(own_key, own_value)| own_key[..] == key[..] && !own_value.is_empty());
        if held || value.is_empty() {
            continue;
        }
        rows.push((key.into_vec(), value.into_vec()));
        copied += 1;
        if rows.len() >= CHECKPOINT_WRITE_BATCH {
            put_rows_to(target, table, std::mem::take(&mut rows))?;
        }
    }
    put_rows_to(target, table, rows)?;
    Ok(copied)
}

/// Slots from which a checkpoint's storage trie is built by the bulk sorted builder rather
/// than in memory.
const CHECKPOINT_BULK_STORAGE_SLOTS: usize = 1024;

/// Most accounts a checkpoint install takes in one chunk (see
/// `Store::install_checkpoint_chunk`).
const CHECKPOINT_CHUNK_ACCOUNTS: usize = 16_384;

/// Slots of small storages past which a checkpoint install ends a chunk: enough to keep every
/// thread busy, few enough to keep a chunk to tens of megabytes.
const CHECKPOINT_CHUNK_SLOTS: usize = 262_144;

/// Takes the next accounts of a checkpoint (see [`Store::install_verified_checkpoint`]), up
/// to [`CHECKPOINT_CHUNK_ACCOUNTS`] of them or [`CHECKPOINT_CHUNK_SLOTS`] slots among their
/// small storages: checks each account's order and code, builds and checks every storage
/// trie, writing its nodes, queues the flat values, and queues the accounts' leaves in
/// `ready` for the state trie, in order.
///
/// Storages of fewer than [`CHECKPOINT_BULK_STORAGE_SLOTS`] slots, nearly all of them, are
/// built side by side on the thread pool, each in memory, and their nodes written together;
/// larger ones stream through the bulk builder one at a time, as it runs a writer pool of its
/// own. Storage trie nodes are written in key order, account after account: the small
/// storages queued before a large one are built and written before it is, and the large one's
/// nodes, which its builder gives in no order, are sorted once it is built (see
/// [`CheckpointRows::storage_trie_built`]).
#[allow(clippy::too_many_arguments)]
fn install_checkpoint_chunk<A, S>(
    out: &dyn CheckpointRows,
    accounts: &mut A,
    previous: &mut Option<H256>,
    storages: &mut std::iter::Peekable<S>,
    code_hashes: &rustc_hash::FxHashSet<H256>,
    sink: &mut CheckpointSink,
    counts: &mut CheckpointCounts,
    ready: &mut std::collections::VecDeque<(H256, Vec<u8>)>,
) -> Result<(), StoreError>
where
    A: Iterator<Item = Result<(H256, AccountState), StoreError>>,
    S: Iterator<Item = Result<(H256, H256, U256), StoreError>> + Send,
{
    // The chunk's accounts in order, each with the position of its storage among the
    // chunk's small ones, if it has one.
    let mut chunk: Vec<(H256, AccountState, Option<usize>)> = Vec::new();
    // The small storages queued and not built yet, in account order, and the roots of those
    // built, by position.
    let mut small: Vec<QueuedStorage> = Vec::new();
    let mut small_roots: Vec<H256> = Vec::new();
    let mut small_slots = 0usize;
    while chunk.len() < CHECKPOINT_CHUNK_ACCOUNTS && small_slots < CHECKPOINT_CHUNK_SLOTS {
        let Some(entry) = accounts.next() else {
            break;
        };
        let (hashed_address, state) = entry?;
        if previous.is_some_and(|previous| hashed_address <= previous) {
            return Err(StoreError::Custom(format!(
                "checkpoint accounts out of order at {hashed_address:#x}"
            )));
        }
        *previous = Some(hashed_address);
        if state.code_hash != *ethrex_common::constants::EMPTY_KECCAK_HASH
            && !code_hashes.contains(&state.code_hash)
        {
            return Err(StoreError::Custom(format!(
                "checkpoint account {hashed_address:#x} has code {:#x}, which it does not hold",
                state.code_hash
            )));
        }
        // Slots sort by account first: any before this account's belong to none.
        match storages.peek() {
            Some(Ok((slot_account, _, _))) if *slot_account < hashed_address => {
                return Err(StoreError::Custom(format!(
                    "checkpoint slots of account {slot_account:#x}, which it does not hold"
                )));
            }
            Some(Err(_)) => {
                if let Some(Err(error)) = storages.next() {
                    return Err(error);
                }
            }
            _ => {}
        }

        let mut slots = AccountSlots::new(hashed_address, storages, &mut sink.slots);
        let head: Vec<(H256, Vec<u8>)> =
            slots.by_ref().take(CHECKPOINT_BULK_STORAGE_SLOTS).collect();
        let pending = if head.len() < CHECKPOINT_BULK_STORAGE_SLOTS {
            counts.storage_slots += slots.finish()?;
            if head.is_empty() {
                if state.storage_root != *EMPTY_TRIE_HASH {
                    return Err(StoreError::Custom(format!(
                        "checkpoint account {hashed_address:#x} has storage root {:#x} and \
                         no slots",
                        state.storage_root
                    )));
                }
                None
            } else {
                small_slots += head.len();
                small.push((hashed_address, head));
                Some(small_roots.len() + small.len() - 1)
            }
        } else {
            // Every storage trie node before this account's goes out first.
            build_small_checkpoint_storages(out, &mut small, &mut small_roots)?;
            let db = out.storage_trie_db(hashed_address)?;
            let root = {
                let mut all = head.into_iter().chain(slots.by_ref());
                ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap(db.as_ref(), &mut all)
                    .map_err(|error| {
                        StoreError::Custom(format!(
                            "rebuilding the storage trie of {hashed_address:#x}: {error}"
                        ))
                    })?
            };
            // The builder's writers are done: its nodes go out before any later account's.
            drop(db);
            out.storage_trie_built()?;
            counts.storage_slots += slots.finish()?;
            check_checkpoint_storage_root(hashed_address, root, &state)?;
            None
        };
        chunk.push((hashed_address, state, pending));
    }

    // The small storages left. Their flat values are queued already.
    build_small_checkpoint_storages(out, &mut small, &mut small_roots)?;

    for (hashed_address, state, pending) in chunk {
        if let Some(index) = pending {
            let root = small_roots.get(index).copied().ok_or_else(|| {
                StoreError::Custom("a checkpoint storage was not built".to_string())
            })?;
            check_checkpoint_storage_root(hashed_address, root, &state)?;
        }
        let encoded = state.encode_to_vec();
        sink.accounts
            .push((account_leaf_key(&hashed_address).to_vec(), encoded.clone()));
        counts.accounts += 1;
        ready.push_back((hashed_address, encoded));
    }
    sink.flush_if_full(out)
}

/// Builds the small storages queued in `pending` (see [`install_checkpoint_chunk`]), taking
/// them, side by side on the thread pool, each in memory, and writes their nodes in key
/// order: account after account, as they were queued, each account's nodes sorted. Their
/// roots are appended to `roots`, in that order.
fn build_small_checkpoint_storages(
    out: &dyn CheckpointRows,
    pending: &mut Vec<QueuedStorage>,
    roots: &mut Vec<H256>,
) -> Result<(), StoreError> {
    if pending.is_empty() {
        return Ok(());
    }
    let built = {
        use rayon::prelude::*;
        std::mem::take(pending)
            .into_par_iter()
            .map(|(hashed_address, slots)| -> Result<_, StoreError> {
                let mut trie = Trie::new_temp();
                for (slot, value) in slots {
                    trie.insert(slot.0.to_vec(), value)?;
                }
                let (root, nodes) = trie.collect_changes_since_last_hash(&NativeCrypto);
                // Every key starts with the account's, so sorting each account's nodes and
                // keeping the accounts in order sorts them all.
                let mut rows: Vec<(Vec<u8>, Vec<u8>)> = nodes
                    .into_iter()
                    .filter_map(|(path, node)| {
                        let key = apply_prefix(Some(hashed_address), path).into_vec();
                        (!classify_trie_key(key.len()).0).then_some((key, node))
                    })
                    .collect();
                rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                Ok((root, rows))
            })
            .collect::<Result<Vec<_>, StoreError>>()?
    };
    let mut node_rows = Vec::with_capacity(built.iter().map(|(_, rows)| rows.len()).sum());
    for (root, rows) in built {
        roots.push(root);
        node_rows.extend(rows);
    }
    out.put(STORAGE_TRIE_NODES, node_rows)
}

/// The slots of one account at the front of a checkpoint's slots, sorted by account and slot:
/// each is checked to follow the one before and to be non-zero, and its flat value queued in
/// `flat` as it is read. Stops at the first slot of another account, or at the first error,
/// which [`Self::finish`] returns.
struct AccountSlots<'a, S: Iterator<Item = Result<(H256, H256, U256), StoreError>>> {
    hashed_address: H256,
    storages: &'a mut std::iter::Peekable<S>,
    flat: &'a mut Vec<(Vec<u8>, Vec<u8>)>,
    previous: Option<H256>,
    failure: Option<StoreError>,
    count: u64,
}

impl<'a, S: Iterator<Item = Result<(H256, H256, U256), StoreError>>> AccountSlots<'a, S> {
    fn new(
        hashed_address: H256,
        storages: &'a mut std::iter::Peekable<S>,
        flat: &'a mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Self {
        Self {
            hashed_address,
            storages,
            flat,
            previous: None,
            failure: None,
            count: 0,
        }
    }

    /// How many slots were read, or the error that stopped them.
    pub(crate) fn finish(self) -> Result<u64, StoreError> {
        match self.failure {
            Some(error) => Err(error),
            None => Ok(self.count),
        }
    }
}

impl<S: Iterator<Item = Result<(H256, H256, U256), StoreError>>> Iterator for AccountSlots<'_, S> {
    type Item = (H256, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.failure.is_some() {
            return None;
        }
        match self.storages.peek()? {
            Ok((slot_account, _, _)) if *slot_account == self.hashed_address => {}
            Ok(_) => return None,
            Err(_) => {
                if let Some(Err(error)) = self.storages.next() {
                    self.failure = Some(error);
                }
                return None;
            }
        }
        let Some(Ok((_, slot, value))) = self.storages.next() else {
            return None;
        };
        if self.previous.is_some_and(|previous| slot <= previous) || value.is_zero() {
            self.failure = Some(StoreError::Custom(format!(
                "checkpoint slot {slot:#x} of account {:#x} is out of order or zero",
                self.hashed_address
            )));
            return None;
        }
        self.previous = Some(slot);
        self.count += 1;
        let encoded = value.encode_to_vec();
        self.flat.push((
            prefixed_storage_leaf_key(&self.hashed_address, slot.as_fixed_bytes()).to_vec(),
            encoded.clone(),
        ));
        Some((slot, encoded))
    }
}

/// Checks that the storage trie of the checkpoint account at `hashed_address`, rebuilt from
/// its slots, hashes to `root`, the storage root the account carries.
fn check_checkpoint_storage_root(
    hashed_address: H256,
    root: H256,
    state: &AccountState,
) -> Result<(), StoreError> {
    if root == state.storage_root {
        return Ok(());
    }
    Err(StoreError::Custom(format!(
        "checkpoint storage of account {hashed_address:#x} hashes to {root:#x}, the account \
         says {:#x}",
        state.storage_root
    )))
}

/// Where a checkpoint install puts the rows it builds (see [`Store::install_verified_checkpoint`]):
/// the store itself, or one shard's files of a sharded install (see [`ShardRows`]).
pub(crate) trait CheckpointRows: Sync {
    /// Puts `rows` in `table`. Rows of [`STORAGE_TRIE_NODES`] come in ascending key order,
    /// each above every storage trie node put before.
    fn put(&self, table: &'static str, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError>;

    /// A database the storage trie of `hashed_address` puts its nodes in as it is built.
    fn storage_trie_db(&self, hashed_address: H256) -> Result<Box<dyn TrieDB + '_>, StoreError>;

    /// Puts `rows`, nodes of the storage trie a builder is writing through a database of
    /// [`Self::storage_trie_db`], in no particular order, from any of its writer threads.
    fn put_storage_trie_nodes(&self, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError> {
        self.put(STORAGE_TRIE_NODES, rows)
    }

    /// Says the storage trie being built through [`Self::storage_trie_db`] is done, every one
    /// of its nodes put: they come before any storage trie node put after this.
    fn storage_trie_built(&self) -> Result<(), StoreError> {
        Ok(())
    }
}

/// A checkpoint install's rows written to the store as they come.
struct StoreRows<'a>(&'a Store);

impl CheckpointRows for StoreRows<'_> {
    fn put(&self, table: &'static str, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError> {
        self.0.put_rows(table, rows)
    }

    fn storage_trie_db(&self, hashed_address: H256) -> Result<Box<dyn TrieDB + '_>, StoreError> {
        Ok(Box::new(BackendTrieDB::new_for_account_storage(
            self.0.backend_arc(),
            hashed_address,
            self.0.last_written()?,
        )?))
    }
}

/// A trie database a checkpoint's trie is built into from sorted values, which only writes:
/// it puts each node in `rows` under the key and in the table the store's own trie database
/// writes it to (see [`BackendTrieDB`]), and reads nothing. With `top`, the node built at the
/// trie's root path is kept there instead, for a shard's subtrie, whose root the shards' root
/// is built from (see [`stitch_checkpoint_state_root`]).
struct RowsTrieDB<'a> {
    rows: &'a dyn CheckpointRows,
    prefix: Option<H256>,
    nodes_table: &'static str,
    flat_table: &'static str,
    top: Option<&'a Mutex<Option<Node>>>,
}

impl<'a> RowsTrieDB<'a> {
    /// The database of a shard's subtrie of the state trie, its root node kept in `top`.
    fn for_state_shard(rows: &'a dyn CheckpointRows, top: &'a Mutex<Option<Node>>) -> Self {
        Self {
            rows,
            prefix: None,
            nodes_table: ACCOUNT_TRIE_NODES,
            flat_table: ACCOUNT_FLATKEYVALUE,
            top: Some(top),
        }
    }

    /// The database of the storage trie of `hashed_address`.
    fn for_storage(rows: &'a dyn CheckpointRows, hashed_address: H256) -> Self {
        Self {
            rows,
            prefix: Some(hashed_address),
            nodes_table: STORAGE_TRIE_NODES,
            flat_table: STORAGE_FLATKEYVALUE,
            top: None,
        }
    }

    /// Puts the encoded nodes of `nodes`, by path, in their tables, keeping the root's
    /// (decoded by `root`) in `top` when there is one.
    fn put_nodes(
        &self,
        nodes: impl Iterator<Item = (Nibbles, Vec<u8>)>,
        mut root: impl FnMut(&[u8]) -> Result<Node, TrieError>,
    ) -> Result<(), TrieError> {
        let mut node_rows = Vec::new();
        let mut flat_rows = Vec::new();
        for (path, encoded) in nodes {
            if path.is_empty()
                && let Some(top) = self.top
            {
                let node = root(&encoded)?;
                let mut kept = top.lock().map_err(|_| TrieError::LockError)?;
                *kept = Some(node);
                continue;
            }
            let key = apply_prefix(self.prefix, path).into_vec();
            if classify_trie_key(key.len()).0 {
                flat_rows.push((key, encoded));
            } else {
                node_rows.push((key, encoded));
            }
        }
        for (table, rows) in [(self.nodes_table, node_rows), (self.flat_table, flat_rows)] {
            if !rows.is_empty() {
                // A storage trie's builder writes its nodes in no order (see
                // `CheckpointRows::put_storage_trie_nodes`).
                let put = if table == STORAGE_TRIE_NODES {
                    self.rows.put_storage_trie_nodes(rows)
                } else {
                    self.rows.put(table, rows)
                };
                put.map_err(|error| {
                    TrieError::DbError(anyhow::anyhow!("Failed to write batch: {error}"))
                })?;
            }
        }
        Ok(())
    }
}

impl TrieDB for RowsTrieDB<'_> {
    fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        Ok(None)
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        self.put_nodes(key_values.into_iter(), |encoded| {
            Node::decode(encoded).map_err(TrieError::RLPDecode)
        })
    }

    fn put_batch_no_alloc(&self, key_values: &[(Nibbles, Node)]) -> Result<(), TrieError> {
        // The root node is kept as built, not decoded back from its encoding.
        let root = key_values
            .iter()
            .find(|(path, _)| path.is_empty())
            .map(|(_, node)| node.clone());
        self.put_nodes(
            key_values
                .iter()
                .map(|(path, node)| (path.clone(), node.encode_to_vec())),
            |_| {
                root.clone().ok_or_else(|| {
                    TrieError::DbError(anyhow::anyhow!("a root node without its node"))
                })
            },
        )
    }
}

/// Codes a checkpoint install checks on the thread pool at a time.
const CHECKPOINT_CODE_CHUNK: usize = 4_096;

/// Checks a checkpoint's codes against their hashes, [`CHECKPOINT_CODE_CHUNK`] at a time on
/// the thread pool, counting them in `counts`, and hands each chunk, in the order given, to
/// `emit`. Returns their hashes. The first code that does not hash to its hash, or the first
/// error, stops them.
fn verify_checkpoint_codes<C>(
    codes: C,
    counts: &mut CheckpointCounts,
    mut emit: impl FnMut(Vec<(H256, Code)>) -> Result<(), StoreError>,
) -> Result<rustc_hash::FxHashSet<H256>, StoreError>
where
    C: Iterator<Item = Result<(H256, ethrex_common::Bytes), StoreError>>,
{
    let mut code_hashes: rustc_hash::FxHashSet<H256> = Default::default();
    let mut codes = codes;
    loop {
        let chunk = codes
            .by_ref()
            .take(CHECKPOINT_CODE_CHUNK)
            .collect::<Result<Vec<_>, StoreError>>()?;
        if chunk.is_empty() {
            return Ok(code_hashes);
        }
        let checked = chunk
            .into_par_iter()
            .map(|(code_hash, bytecode)| {
                let code = Code::from_bytecode(bytecode, &NativeCrypto);
                if code.hash != code_hash {
                    return Err(StoreError::Custom(format!(
                        "checkpoint code {code_hash:#x} hashes to {:#x}",
                        code.hash
                    )));
                }
                Ok((code_hash, code))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        for (code_hash, _) in &checked {
            code_hashes.insert(*code_hash);
            counts.codes += 1;
        }
        emit(checked)?;
    }
}

/// Runs `shard` once for each of the 16 nibbles, each on a thread of its own, side by side,
/// and returns the results in nibble order. A shard that fails sets the flag every shard is
/// given, which the others check to stop early (see [`CHECKPOINT_SHARD_STOPPED`]); the error
/// returned is that of a shard that failed rather than that of one it stopped.
pub(crate) fn run_checkpoint_shards<T: Send>(
    shard: impl Fn(u8, &std::sync::atomic::AtomicBool) -> Result<T, StoreError> + Sync,
) -> Result<Vec<T>, StoreError> {
    let failed = std::sync::atomic::AtomicBool::new(false);
    let results: Vec<Result<T, StoreError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16u8)
            .map(|nibble| {
                let shard = &shard;
                let failed = &failed;
                scope.spawn(move || {
                    let outcome = shard(nibble, failed);
                    if outcome.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    outcome
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(StoreError::Custom(
                        "a checkpoint shard panicked".to_string(),
                    ))
                })
            })
            .collect()
    });
    let mut stopped = None;
    let mut outcomes = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(outcome) => outcomes.push(outcome),
            Err(StoreError::Custom(message)) if message == CHECKPOINT_SHARD_STOPPED => {
                stopped = Some(StoreError::Custom(message));
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = stopped {
        return Err(error);
    }
    Ok(outcomes)
}

/// What one shard of a sharded checkpoint install's codes gives back (see
/// [`install_checkpoint_code_shard`]).
pub(crate) struct CodeShard {
    /// The hashes of the shard's codes.
    pub(crate) hashes: rustc_hash::FxHashSet<H256>,
    /// How many codes the shard holds.
    pub(crate) count: u64,
    /// The rows it kept where the database takes no sorted files.
    pub(crate) rows: Vec<TableRows>,
}

/// Checks and writes, with their lengths, the codes of one shard of a sharded checkpoint
/// install (see [`Store::install_verified_checkpoint_sharded`]): those whose hash starts with
/// `nibble`, each checked against its hash, to start with that nibble and to follow the one
/// before. They go into sorted files the database takes whole, or, without `files`, into rows
/// kept until the whole state holds.
pub(crate) fn install_checkpoint_code_shard<C>(
    nibble: u8,
    codes: C,
    files: Option<&InstallFiles>,
) -> Result<CodeShard, StoreError>
where
    C: Iterator<Item = Result<(H256, ethrex_common::Bytes), StoreError>>,
{
    let mut counts = CheckpointCounts::default();
    let mut sorted = files.map(|files| {
        (
            SortedFile::new(files, ACCOUNT_CODES),
            SortedFile::new(files, ACCOUNT_CODE_METADATA),
        )
    });
    let mut code_rows = Vec::new();
    let mut metadata_rows = Vec::new();
    let mut previous: Option<H256> = None;
    let hashes = verify_checkpoint_codes(codes, &mut counts, |chunk| {
        for (code_hash, code) in chunk {
            if code_hash.0[0] >> 4 != nibble {
                return Err(StoreError::Custom(format!(
                    "checkpoint code {code_hash:#x} given to the shard of nibble {nibble:x}"
                )));
            }
            if previous.is_some_and(|previous| code_hash <= previous) {
                return Err(StoreError::Custom(format!(
                    "checkpoint codes out of order at {code_hash:#x}"
                )));
            }
            previous = Some(code_hash);
            let row = encode_code(&code);
            let metadata = (code.len() as u64).to_be_bytes();
            match sorted.as_mut() {
                Some((code_file, metadata_file)) => {
                    code_file.put(code_hash.as_bytes(), &row)?;
                    metadata_file.put(code_hash.as_bytes(), &metadata)?;
                }
                None => {
                    code_rows.push((code_hash.as_bytes().to_vec(), row));
                    metadata_rows.push((code_hash.as_bytes().to_vec(), metadata.to_vec()));
                }
            }
        }
        Ok(())
    })?;
    if let Some((code_file, metadata_file)) = sorted {
        code_file.finish()?;
        metadata_file.finish()?;
    }
    Ok(CodeShard {
        hashes,
        count: counts.codes,
        rows: vec![
            (ACCOUNT_CODES, code_rows),
            (ACCOUNT_CODE_METADATA, metadata_rows),
        ],
    })
}

/// Sorted files a checkpoint install writes for the database to take whole (see
/// [`StorageBackend::sst_ingest_dir`]), in a directory of their own inside the database's,
/// removed with whatever is left in it once the install is done or failed.
pub(crate) struct InstallFiles {
    backend: Arc<dyn StorageBackend>,
    dir: PathBuf,
    next: AtomicUsize,
    /// The finished files that hold rows, by table, in the order they were finished.
    kept: Mutex<Vec<(&'static str, PathBuf)>>,
}

impl InstallFiles {
    /// A fresh directory for the backend's sorted files, or `None` when it takes none.
    pub(crate) fn new(backend: &Arc<dyn StorageBackend>) -> Result<Option<Self>, StoreError> {
        let Some(root) = backend.sst_ingest_dir() else {
            return Ok(None);
        };
        static INSTALLS: AtomicUsize = AtomicUsize::new(0);
        let dir = root.join(format!(
            "checkpoint-{}-{}",
            std::process::id(),
            INSTALLS.fetch_add(1, Ordering::Relaxed)
        ));
        let io = |error: std::io::Error| {
            StoreError::Custom(format!("checkpoint files in {}: {error}", dir.display()))
        };
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(io)?;
        }
        std::fs::create_dir_all(&dir).map_err(io)?;
        Ok(Some(Self {
            backend: backend.clone(),
            dir,
            next: AtomicUsize::new(0),
            kept: Mutex::new(Vec::new()),
        }))
    }

    /// A path for a new file of `name`.
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!(
            "{name}_{}.sst",
            self.next.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Takes every kept file into its table, a table's files at once: the files of one table
    /// hold key ranges that do not overlap.
    pub(crate) fn ingest(&self) -> Result<(), StoreError> {
        let kept = std::mem::take(&mut *self.kept.lock().map_err(|_| StoreError::LockError)?);
        let mut tables: Vec<(&'static str, Vec<PathBuf>)> = Vec::new();
        for (table, path) in kept {
            match tables.iter_mut().find(|(name, _)| *name == table) {
                Some((_, paths)) => paths.push(path),
                None => tables.push((table, vec![path])),
            }
        }
        for (table, paths) in tables {
            self.backend.ingest_sst_files(table, &paths)?;
        }
        Ok(())
    }
}

impl Drop for InstallFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Rows of one table, given in strictly ascending key order, written to a sorted file the
/// database takes whole (see [`InstallFiles`]), opened at the first row. A key out of order
/// fails the write.
pub(crate) struct SortedFile<'a> {
    files: &'a InstallFiles,
    table: &'static str,
    writer: Option<(Box<dyn SortedFileWriter + 'a>, PathBuf)>,
}

impl<'a> SortedFile<'a> {
    pub(crate) fn new(files: &'a InstallFiles, table: &'static str) -> Self {
        Self {
            files,
            table,
            writer: None,
        }
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        if self.writer.is_none() {
            let files: &'a InstallFiles = self.files;
            let path = files.path(self.table);
            let writer = files.backend.sst_file_writer(self.table, &path)?;
            self.writer = Some((writer, path));
        }
        match self.writer.as_mut() {
            Some((writer, _)) => writer.put(key, value),
            None => Err(StoreError::Custom(
                "a sorted file was not opened".to_string(),
            )),
        }
    }

    /// Finishes the file and keeps it to be taken in, unless it holds no row.
    pub(crate) fn finish(self) -> Result<(), StoreError> {
        if let Some((writer, path)) = self.writer
            && writer.finish()?
        {
            self.files
                .kept
                .lock()
                .map_err(|_| StoreError::LockError)?
                .push((self.table, path));
        }
        Ok(())
    }
}

/// Bytes of rows a [`SortedRows`] holds in memory before it writes them out as a sorted run.
const CHECKPOINT_SORT_RUN_BYTES: usize = 128 * 1024 * 1024;

/// Bytes of the buffer a [`SortedRows`] writes each sorted run through, and reads it back
/// through when it merges them.
const CHECKPOINT_RUN_IO_BUFFER: usize = 256 * 1024;

/// Rows of one table given in any order, sorted into one sorted file at the end, holding at
/// most [`CHECKPOINT_SORT_RUN_BYTES`] of them in memory: each time the rows held reach it they
/// are sorted and written out as a run, and the runs are merged at the end. Of two rows under
/// one key the one given last is kept, as a later write of a key replaces an earlier one.
pub(crate) struct SortedRows {
    dir: PathBuf,
    name: String,
    rows: Vec<(Vec<u8>, Vec<u8>)>,
    bytes: usize,
    /// Bytes of rows held at which they are written out as a run.
    run_bytes: usize,
    runs: Vec<PathBuf>,
}

impl SortedRows {
    fn new(dir: &Path, name: String) -> Self {
        Self {
            dir: dir.to_path_buf(),
            name,
            rows: Vec::new(),
            bytes: 0,
            run_bytes: CHECKPOINT_SORT_RUN_BYTES,
            runs: Vec::new(),
        }
    }

    fn push(&mut self, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError> {
        for row in rows {
            self.bytes = self
                .bytes
                .saturating_add(row.0.len().saturating_add(row.1.len()));
            self.rows.push(row);
        }
        if self.bytes >= self.run_bytes {
            self.spill()?;
        }
        Ok(())
    }

    /// Whether no row was given since it was made or last drained.
    fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.runs.is_empty()
    }

    /// The rows held, by key, the last given of each key kept.
    fn take_sorted(&mut self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut rows = std::mem::take(&mut self.rows);
        self.bytes = 0;
        // Stable: rows under one key keep the order they were given in.
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let mut sorted: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rows.len());
        for row in rows {
            match sorted.last_mut() {
                Some(last) if last.0 == row.0 => *last = row,
                _ => sorted.push(row),
            }
        }
        sorted
    }

    /// Writes the rows held out as a sorted run.
    fn spill(&mut self) -> Result<(), StoreError> {
        let rows = self.take_sorted();
        if rows.is_empty() {
            return Ok(());
        }
        let path = self
            .dir
            .join(format!("{}_run{}.rows", self.name, self.runs.len()));
        let io = |error: std::io::Error| {
            StoreError::Custom(format!("checkpoint run {}: {error}", path.display()))
        };
        let file = std::fs::File::create(&path).map_err(io)?;
        let mut writer = std::io::BufWriter::with_capacity(CHECKPOINT_RUN_IO_BUFFER, file);
        for (key, value) in rows {
            for bytes in [&key, &value] {
                let len = u32::try_from(bytes.len()).map_err(|_| {
                    StoreError::Custom("a checkpoint row too large to sort".to_string())
                })?;
                writer.write_all(&len.to_be_bytes()).map_err(io)?;
                writer.write_all(bytes).map_err(io)?;
            }
        }
        writer.flush().map_err(io)?;
        self.runs.push(path);
        Ok(())
    }

    /// Writes every row given to `file`, in key order.
    fn finish(mut self, file: &mut SortedFile<'_>) -> Result<(), StoreError> {
        self.drain_into(file)
    }

    /// Writes every row given so far to `file`, in key order, and starts over empty, its
    /// runs removed, to take the rows of another range.
    fn drain_into(&mut self, file: &mut SortedFile<'_>) -> Result<(), StoreError> {
        if self.runs.is_empty() {
            for (key, value) in self.take_sorted() {
                file.put(&key, &value)?;
            }
            return Ok(());
        }
        self.spill()?;
        let runs = std::mem::take(&mut self.runs);
        let merged = Self::merge_runs(&runs, file);
        for path in &runs {
            let _ = std::fs::remove_file(path);
        }
        merged
    }

    /// Writes the rows of the sorted runs at `runs` to `file`, in key order, and of rows under
    /// one key the one of the latest run.
    fn merge_runs(runs: &[PathBuf], file: &mut SortedFile<'_>) -> Result<(), StoreError> {
        let mut readers = runs
            .iter()
            .map(|path| {
                std::fs::File::open(path)
                    .map(|run| std::io::BufReader::with_capacity(CHECKPOINT_RUN_IO_BUFFER, run))
                    .map_err(|error| {
                        StoreError::Custom(format!("checkpoint run {}: {error}", path.display()))
                    })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        // The smallest key first, and of one key the copy of the latest run.
        type RunRow = std::cmp::Reverse<(Vec<u8>, std::cmp::Reverse<usize>, Vec<u8>)>;
        let mut heap: std::collections::BinaryHeap<RunRow> = std::collections::BinaryHeap::new();
        for (run, reader) in readers.iter_mut().enumerate() {
            if let Some((key, value)) = read_sorted_row(reader)? {
                heap.push(std::cmp::Reverse((key, std::cmp::Reverse(run), value)));
            }
        }
        let mut last: Option<Vec<u8>> = None;
        while let Some(std::cmp::Reverse((key, std::cmp::Reverse(run), value))) = heap.pop() {
            let reader = readers
                .get_mut(run)
                .ok_or_else(|| StoreError::Custom("a checkpoint run went missing".to_string()))?;
            if let Some((next_key, next_value)) = read_sorted_row(reader)? {
                heap.push(std::cmp::Reverse((
                    next_key,
                    std::cmp::Reverse(run),
                    next_value,
                )));
            }
            if last.as_ref() == Some(&key) {
                // An earlier run's copy of a key a later run gave.
                continue;
            }
            file.put(&key, &value)?;
            last = Some(key);
        }
        Ok(())
    }
}

/// The next row of a sorted run (see [`SortedRows::spill`]), `None` at its end.
fn read_sorted_row(
    reader: &mut std::io::BufReader<std::fs::File>,
) -> Result<Option<Row>, StoreError> {
    use std::io::{BufRead, Read};
    let io = |error: std::io::Error| StoreError::Custom(format!("checkpoint run: {error}"));
    if reader.fill_buf().map_err(io)?.is_empty() {
        return Ok(None);
    }
    let mut read = || -> Result<Vec<u8>, StoreError> {
        let mut len = [0u8; 4];
        reader.read_exact(&mut len).map_err(io)?;
        let mut bytes = vec![0u8; u32::from_be_bytes(len) as usize];
        reader.read_exact(&mut bytes).map_err(io)?;
        Ok(bytes)
    };
    let key = read()?;
    let value = read()?;
    Ok(Some((key, value)))
}

/// Where one shard of a sharded checkpoint install puts its rows (see
/// [`Store::install_verified_checkpoint_sharded`]): sorted files the database takes whole once
/// every shard holds, the flat key-values and the storage trie nodes as they come, in order,
/// and the state trie nodes, which a trie built from sorted values gives children first,
/// sorted at the end; or, where the database takes no such files, rows kept until then.
// A shard holds one of these at a time, moved a few times: boxing the files would save nothing.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ShardRows<'a> {
    Files {
        account_flat: Mutex<SortedFile<'a>>,
        storage_flat: Mutex<SortedFile<'a>>,
        account_nodes: Mutex<SortedRows>,
        /// Storage trie nodes, which come in key order (see [`CheckpointRows::put`]).
        storage_nodes: Mutex<SortedFile<'a>>,
        /// The nodes of the storage trie being built through [`CheckpointRows::storage_trie_db`],
        /// in the order its builder gives them, sorted into `storage_nodes` once it is built.
        building_storage: Mutex<SortedRows>,
        /// The first error a put met. A trie builder drops the errors of its writer threads,
        /// so it is kept here, and the shard fails with it before its rows are taken.
        failure: Mutex<Option<String>>,
        files: &'a InstallFiles,
    },
    Rows(Mutex<Vec<TableRows>>),
}

impl<'a> ShardRows<'a> {
    pub(crate) fn new(files: Option<&'a InstallFiles>, nibble: u8) -> Self {
        match files {
            Some(files) => Self::Files {
                account_flat: Mutex::new(SortedFile::new(files, ACCOUNT_FLATKEYVALUE)),
                storage_flat: Mutex::new(SortedFile::new(files, STORAGE_FLATKEYVALUE)),
                account_nodes: Mutex::new(SortedRows::new(
                    &files.dir,
                    format!("{ACCOUNT_TRIE_NODES}_{nibble}"),
                )),
                storage_nodes: Mutex::new(SortedFile::new(files, STORAGE_TRIE_NODES)),
                building_storage: Mutex::new(SortedRows::new(
                    &files.dir,
                    format!("{STORAGE_TRIE_NODES}_{nibble}"),
                )),
                failure: Mutex::new(None),
                files,
            },
            None => Self::Rows(Mutex::new(Vec::new())),
        }
    }

    /// Finishes the shard's files, keeping them to be taken in, or returns the rows it kept.
    pub(crate) fn finish(self) -> Result<Vec<TableRows>, StoreError> {
        match self {
            Self::Files {
                account_flat,
                storage_flat,
                account_nodes,
                storage_nodes,
                building_storage,
                failure,
                files,
            } => {
                if let Some(error) = failure.into_inner().map_err(|_| StoreError::LockError)? {
                    return Err(StoreError::Custom(error));
                }
                if !building_storage
                    .into_inner()
                    .map_err(|_| StoreError::LockError)?
                    .is_empty()
                {
                    return Err(StoreError::Custom(
                        "a checkpoint storage trie's nodes were never written".to_string(),
                    ));
                }
                for file in [account_flat, storage_flat, storage_nodes] {
                    file.into_inner()
                        .map_err(|_| StoreError::LockError)?
                        .finish()?;
                }
                let mut file = SortedFile::new(files, ACCOUNT_TRIE_NODES);
                account_nodes
                    .into_inner()
                    .map_err(|_| StoreError::LockError)?
                    .finish(&mut file)?;
                file.finish()?;
                Ok(Vec::new())
            }
            Self::Rows(rows) => rows.into_inner().map_err(|_| StoreError::LockError),
        }
    }
}

/// `result`, its error, if it is one, also kept in `failure` unless an earlier one is (see
/// [`ShardRows`]).
fn remember_failure<T>(
    failure: &Mutex<Option<String>>,
    result: Result<T, StoreError>,
) -> Result<T, StoreError> {
    if let Err(error) = &result
        && let Ok(mut kept) = failure.lock()
        && kept.is_none()
    {
        *kept = Some(error.to_string());
    }
    result
}

impl CheckpointRows for ShardRows<'_> {
    fn put(&self, table: &'static str, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        match self {
            Self::Files {
                account_flat,
                storage_flat,
                account_nodes,
                storage_nodes,
                failure,
                ..
            } => {
                let in_order = |file: &Mutex<SortedFile<'_>>,
                                rows: Vec<(Vec<u8>, Vec<u8>)>|
                 -> Result<(), StoreError> {
                    let mut file = file.lock().map_err(|_| StoreError::LockError)?;
                    for (key, value) in &rows {
                        file.put(key, value)?;
                    }
                    Ok(())
                };
                let put = if table == ACCOUNT_FLATKEYVALUE {
                    in_order(account_flat, rows)
                } else if table == STORAGE_FLATKEYVALUE {
                    in_order(storage_flat, rows)
                } else if table == ACCOUNT_TRIE_NODES {
                    account_nodes
                        .lock()
                        .map_err(|_| StoreError::LockError)
                        .and_then(|mut sorted| sorted.push(rows))
                } else if table == STORAGE_TRIE_NODES {
                    in_order(storage_nodes, rows)
                } else {
                    Err(StoreError::Custom(format!(
                        "a checkpoint shard writes no rows to {table}"
                    )))
                };
                remember_failure(failure, put)
            }
            Self::Rows(kept) => {
                kept.lock()
                    .map_err(|_| StoreError::LockError)?
                    .push((table, rows));
                Ok(())
            }
        }
    }

    fn storage_trie_db(&self, hashed_address: H256) -> Result<Box<dyn TrieDB + '_>, StoreError> {
        Ok(Box::new(RowsTrieDB::for_storage(self, hashed_address)))
    }

    fn put_storage_trie_nodes(&self, rows: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), StoreError> {
        match self {
            Self::Files {
                building_storage,
                failure,
                ..
            } => {
                let put = building_storage
                    .lock()
                    .map_err(|_| StoreError::LockError)
                    .and_then(|mut sorted| sorted.push(rows));
                remember_failure(failure, put)
            }
            Self::Rows(_) => self.put(STORAGE_TRIE_NODES, rows),
        }
    }

    fn storage_trie_built(&self) -> Result<(), StoreError> {
        match self {
            Self::Files {
                storage_nodes,
                building_storage,
                failure,
                ..
            } => {
                // A node the builder failed to put is missing: the trie cannot go in.
                if let Some(error) = failure.lock().map_err(|_| StoreError::LockError)?.clone() {
                    return Err(StoreError::Custom(error));
                }
                let mut sorted = building_storage.lock().map_err(|_| StoreError::LockError)?;
                let mut file = storage_nodes.lock().map_err(|_| StoreError::LockError)?;
                let drained = sorted.drain_into(&mut file);
                remember_failure(failure, drained)
            }
            Self::Rows(_) => Ok(()),
        }
    }
}

/// The error a shard of a sharded checkpoint install stops with once another shard failed.
pub(crate) const CHECKPOINT_SHARD_STOPPED: &str = "another shard of the checkpoint failed";

/// What one shard of a sharded checkpoint install gives back: the root node of its subtrie
/// of the state trie, if it holds any account, its counts, and the rows it kept where the
/// database takes no sorted files.
pub(crate) type ShardOutcome = (
    Option<Node>,
    CheckpointCounts,
    Vec<(&'static str, Vec<(Vec<u8>, Vec<u8>)>)>,
);

/// Builds one shard of a sharded checkpoint install (see
/// [`Store::install_verified_checkpoint_sharded`]): the accounts whose hashed address starts
/// with `nibble`, and their slots, checked and built as [`Store::install_verified_checkpoint`]
/// builds them, every row put in `out`, and the subtrie of the state trie they make, whose
/// root node is returned rather than written. That node sits at the root path, as the
/// state trie of these accounts alone has it.
pub(crate) fn install_checkpoint_shard<A, S>(
    nibble: u8,
    accounts: A,
    storages: S,
    code_hashes: &rustc_hash::FxHashSet<H256>,
    out: &dyn CheckpointRows,
) -> Result<(Option<Node>, CheckpointCounts), StoreError>
where
    A: Iterator<Item = Result<(H256, AccountState), StoreError>> + Send,
    S: Iterator<Item = Result<(H256, H256, U256), StoreError>> + Send,
{
    let outside = |hashed_address: &H256| hashed_address.0[0] >> 4 != nibble;
    let mut accounts = accounts.map(move |entry| {
        let (hashed_address, state) = entry?;
        if outside(&hashed_address) {
            return Err(StoreError::Custom(format!(
                "checkpoint account {hashed_address:#x} given to the shard of nibble {nibble:x}"
            )));
        }
        Ok((hashed_address, state))
    });
    let mut storages = storages
        .map(move |entry| {
            let (hashed_address, slot, value) = entry?;
            if outside(&hashed_address) {
                return Err(StoreError::Custom(format!(
                    "checkpoint slots of account {hashed_address:#x} given to the shard of \
                     nibble {nibble:x}"
                )));
            }
            Ok((hashed_address, slot, value))
        })
        .peekable();
    let mut counts = CheckpointCounts::default();
    let mut failure: Option<StoreError> = None;
    let mut sink = CheckpointSink::default();
    let mut previous: Option<H256> = None;
    let mut ready: std::collections::VecDeque<(H256, Vec<u8>)> = std::collections::VecDeque::new();
    let top: Mutex<Option<Node>> = Mutex::new(None);
    {
        let mut stream = std::iter::from_fn(|| {
            if ready.is_empty() && failure.is_none() {
                let chunk = install_checkpoint_chunk(
                    out,
                    &mut accounts,
                    &mut previous,
                    &mut storages,
                    code_hashes,
                    &mut sink,
                    &mut counts,
                    &mut ready,
                );
                if let Err(error) = chunk {
                    ready.clear();
                    failure = Some(error);
                }
            }
            ready.pop_front()
        });
        let state_db = RowsTrieDB::for_state_shard(out, &top);
        ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap(&state_db, &mut stream).map_err(
            |error| StoreError::Custom(format!("rebuilding the checkpoint's state trie: {error}")),
        )?;
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if let Some(entry) = storages.next() {
        let (hashed_address, _, _) = entry?;
        return Err(StoreError::Custom(format!(
            "checkpoint slots of account {hashed_address:#x}, which it does not hold"
        )));
    }
    sink.flush(out)?;
    let top = top.into_inner().map_err(|_| StoreError::LockError)?;
    Ok((top, counts))
}

/// The state trie's root, and the rows of the nodes above the shards' subtries, of a sharded
/// checkpoint install (see [`Store::install_verified_checkpoint_sharded`]), from `tops`, the
/// root node of each non-empty shard's subtrie by nibble, in nibble order: the nodes the state
/// trie of every account has where the shards' subtries meet, as a trie built from all the
/// accounts at once writes them.
///
/// - No shard: the empty trie, with no node.
/// - One shard: its subtrie is the whole trie, its root node the trie's, at the root path.
/// - More: the root is a branch, whose child under each shard's nibble is the shard's root
///   node with that nibble taken off its path. A shard's root is an extension or a leaf whose
///   path starts with the nibble, as a trie of keys that share their first nibble has it: an
///   extension of that nibble alone stands for the branch below it, at that nibble's path, which
///   the shard wrote already; any other extension, or leaf, goes to that path with the rest of
///   its path. Each child is referenced by its hash, or held inline when its encoding is
///   shorter than one.
pub(crate) fn stitch_checkpoint_state_root(
    tops: Vec<(u8, Node)>,
) -> Result<(H256, Vec<Row>), StoreError> {
    if tops.len() < 2 {
        return Ok(match tops.into_iter().next() {
            None => (*EMPTY_TRIE_HASH, Vec::new()),
            Some((_, top)) => (
                top.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                vec![(Vec::new(), top.encode_to_vec())],
            ),
        });
    }
    let mut choices = BranchNode::EMPTY_CHOICES;
    let mut rows = Vec::new();
    for (nibble, top) in tops {
        let mismatch = || {
            StoreError::Custom(format!(
                "the subtrie of shard {nibble:x} does not start with its nibble"
            ))
        };
        let child: NodeRef = match top {
            Node::Extension(extension) => {
                let (first, rest) = extension
                    .prefix
                    .as_ref()
                    .split_first()
                    .ok_or_else(mismatch)?;
                if *first != nibble {
                    return Err(mismatch());
                }
                if rest.is_empty() {
                    extension.child
                } else {
                    let node: Node =
                        ExtensionNode::new(Nibbles::from_hex(rest.to_vec()), extension.child)
                            .into();
                    let child = node.compute_hash(&NativeCrypto).into();
                    rows.push((vec![nibble], node.encode_to_vec()));
                    child
                }
            }
            Node::Leaf(leaf) => {
                let (first, rest) = leaf.partial.as_ref().split_first().ok_or_else(mismatch)?;
                if *first != nibble {
                    return Err(mismatch());
                }
                let node: Node = LeafNode {
                    partial: Nibbles::from_hex(rest.to_vec()),
                    value: leaf.value,
                }
                .into();
                let child = node.compute_hash(&NativeCrypto).into();
                rows.push((vec![nibble], node.encode_to_vec()));
                child
            }
            Node::Branch(_) => return Err(mismatch()),
        };
        let choice = choices.get_mut(usize::from(nibble)).ok_or_else(mismatch)?;
        *choice = child;
    }
    let root: Node = BranchNode::new(choices).into();
    let state_root = root.compute_hash(&NativeCrypto).finalize(&NativeCrypto);
    rows.push((Vec::new(), root.encode_to_vec()));
    Ok((state_root, rows))
}

/// The flat key-values a checkpoint install queues: accounts and storage slots.
#[derive(Default)]
struct CheckpointSink {
    accounts: Vec<(Vec<u8>, Vec<u8>)>,
    slots: Vec<(Vec<u8>, Vec<u8>)>,
}

impl CheckpointSink {
    fn flush_if_full(&mut self, out: &dyn CheckpointRows) -> Result<(), StoreError> {
        if self.accounts.len() + self.slots.len() >= CHECKPOINT_WRITE_BATCH {
            self.flush(out)?;
        }
        Ok(())
    }

    fn flush(&mut self, out: &dyn CheckpointRows) -> Result<(), StoreError> {
        out.put(ACCOUNT_FLATKEYVALUE, std::mem::take(&mut self.accounts))?;
        out.put(STORAGE_FLATKEYVALUE, std::mem::take(&mut self.slots))
    }
}
