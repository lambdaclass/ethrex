//! Pillar 3a: Key-Grouped Joint Live + Historical Columnar Wire Codec.
//!
//! Encodes a first-nibble shard's complete live + reverse-diff history (`ShardReverseHistory`)
//! grouped by `hashed_address` / `hashed_slot` with:
//! - Leading-byte prefix sharing across strictly ascending 32-byte keys,
//! - ULEB128 delta-varint encoding of strictly ascending block numbers,
//! - Optional Snappy frame compression (`snap::raw`),
//! - Per-frame SHA-256 integrity tags AND a stream-level SHA-256 footer,
//! - Direct emission of sorted `ethrex-archive` KV entries ready for `SstFileWriter` ingestion.
//!
//! Fail-closed on magic/version mismatch, shard-nibble violation, unsorted keys or blocks,
//! truncated frames, corrupted varints, SHA-256 mismatch, or trailing bytes.

use std::collections::BTreeMap;

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;
use sha2::{Digest, Sha256};

use crate::hypersync::temporal_sweep::{ReverseDiffKeyHistory, ShardReverseHistory};

pub const COLUMNAR_MAGIC: &[u8; 8] = b"ETHXCOL1";
pub const COLUMNAR_VERSION: u16 = 1;

/// Frame compression codec for columnar shard wire streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ColumnarCompression {
    None = 0,
    Snappy = 1,
}

impl ColumnarCompression {
    fn from_byte(b: u8) -> Result<Self, StoreError> {
        match b {
            0 => Ok(Self::None),
            1 => Ok(Self::Snappy),
            other => Err(StoreError::Custom(format!(
                "unsupported columnar compression codec {other}"
            ))),
        }
    }
}

/// Statistics returned after encoding or decoding a columnar shard stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnarStats {
    pub shard: u8,
    pub accounts: u64,
    pub storage_accounts: u64,
    pub storage_slots: u64,
    pub diff_entries: u64,
    pub uncompressed_payload_bytes: u64,
    pub wire_bytes: u64,
}

const FRAME_KIND_ACCOUNTS: u8 = 0;
const FRAME_KIND_STORAGE: u8 = 1;

fn write_uleb128(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn read_uleb128(input: &[u8], pos: &mut usize) -> Result<u64, StoreError> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= input.len() {
            return Err(StoreError::Custom("truncated ULEB128 varint".into()));
        }
        let byte = input[*pos];
        *pos += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(StoreError::Custom("ULEB128 varint overflow".into()));
        }
        result |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

fn read_bytes<'a>(input: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], StoreError> {
    if input.len().saturating_sub(*pos) < n {
        return Err(StoreError::Custom(format!(
            "truncated columnar stream: wanted {n} bytes at offset {}",
            *pos
        )));
    }
    let slice = &input[*pos..*pos + n];
    *pos += n;
    Ok(slice)
}

fn encode_opt_value(val: &Option<Vec<u8>>, out: &mut Vec<u8>) {
    match val {
        None => out.push(0),
        Some(bytes) => {
            out.push(1);
            write_uleb128(bytes.len() as u64, out);
            out.extend_from_slice(bytes);
        }
    }
}

fn decode_opt_value(input: &[u8], pos: &mut usize) -> Result<Option<Vec<u8>>, StoreError> {
    let tag = read_bytes(input, pos, 1)?[0];
    match tag {
        0 => Ok(None),
        1 => {
            let len_u64 = read_uleb128(input, pos)?;
            let len = usize::try_from(len_u64).map_err(|_| {
                StoreError::Custom(format!("columnar value length overflow: {len_u64}"))
            })?;
            let data = read_bytes(input, pos, len)?;
            Ok(Some(data.to_vec()))
        }
        other => Err(StoreError::Custom(format!(
            "invalid optional value tag {other} in columnar stream"
        ))),
    }
}

fn common_prefix_len(a: &[u8; 32], b: &[u8; 32]) -> u8 {
    let mut n = 0u8;
    while (n as usize) < 32 && a[n as usize] == b[n as usize] {
        n += 1;
    }
    n
}

fn encode_key_histories(
    histories: &[ReverseDiffKeyHistory],
    start_block: BlockNumber,
    end_block: BlockNumber,
    required_shard: Option<u8>,
) -> Result<(Vec<u8>, u64), StoreError> {
    let mut sorted: Vec<&ReverseDiffKeyHistory> = histories.iter().collect();
    sorted.sort_by_key(|h| h.key);

    let mut payload = Vec::new();
    write_uleb128(sorted.len() as u64, &mut payload);

    let mut prev_key: Option<[u8; 32]> = None;
    let mut diff_entries = 0u64;

    for hist in sorted {
        let key_bytes = hist.key.to_fixed_bytes();
        if let Some(shard) = required_shard
            && (key_bytes[0] >> 4) != shard
        {
            return Err(StoreError::Custom(format!(
                "account key {:#x} does not belong to shard {shard}",
                hist.key
            )));
        }
        if let Some(prev) = prev_key {
            if key_bytes <= prev {
                return Err(StoreError::Custom(format!(
                    "duplicate or unsorted key {:#x} in columnar history",
                    hist.key
                )));
            }
            let shared = common_prefix_len(&prev, &key_bytes);
            payload.push(shared);
            payload.extend_from_slice(&key_bytes[shared as usize..]);
        } else {
            payload.push(0);
            payload.extend_from_slice(&key_bytes);
        }
        prev_key = Some(key_bytes);

        encode_opt_value(&hist.live_value, &mut payload);
        write_uleb128(hist.changes.len() as u64, &mut payload);

        let mut prev_blk = start_block;
        for &(blk, ref pre_val) in &hist.changes {
            if blk <= start_block || blk > end_block {
                return Err(StoreError::Custom(format!(
                    "reverse-diff block {blk} outside ({start_block}, {end_block}] for key {:#x}",
                    hist.key
                )));
            }
            if blk <= prev_blk {
                return Err(StoreError::Custom(format!(
                    "non-increasing reverse-diff block {blk} after {prev_blk} for key {:#x}",
                    hist.key
                )));
            }
            write_uleb128(blk - prev_blk, &mut payload);
            encode_opt_value(pre_val, &mut payload);
            prev_blk = blk;
            diff_entries += 1;
        }
    }

    Ok((payload, diff_entries))
}

fn decode_key_histories(
    payload: &[u8],
    start_block: BlockNumber,
    end_block: BlockNumber,
    required_shard: Option<u8>,
) -> Result<(Vec<ReverseDiffKeyHistory>, u64), StoreError> {
    let mut pos = 0usize;
    let count_u64 = read_uleb128(payload, &mut pos)?;
    let count = usize::try_from(count_u64)
        .map_err(|_| StoreError::Custom(format!("columnar key count overflow: {count_u64}")))?;
    let mut out = Vec::with_capacity(count.min(4096));
    let mut prev_key: Option<[u8; 32]> = None;
    let mut diff_entries = 0u64;

    for _ in 0..count {
        let shared = read_bytes(payload, &mut pos, 1)?[0];
        if shared > 32 {
            return Err(StoreError::Custom(format!(
                "invalid key shared prefix length {shared} > 32"
            )));
        }
        let suffix_len = 32 - usize::from(shared);
        let suffix = read_bytes(payload, &mut pos, suffix_len)?;
        let mut key_bytes = [0u8; 32];
        if shared > 0 {
            let Some(prev) = prev_key else {
                return Err(StoreError::Custom(
                    "first key in frame has non-zero shared prefix".into(),
                ));
            };
            key_bytes[..usize::from(shared)].copy_from_slice(&prev[..usize::from(shared)]);
        }
        key_bytes[usize::from(shared)..].copy_from_slice(suffix);

        if let Some(prev) = prev_key
            && key_bytes <= prev
        {
            return Err(StoreError::Custom(
                "decoded columnar keys are not strictly ascending".into(),
            ));
        }
        if let Some(shard) = required_shard
            && (key_bytes[0] >> 4) != shard
        {
            return Err(StoreError::Custom(format!(
                "decoded account key {:#x} outside declared shard {shard}",
                H256::from(key_bytes)
            )));
        }
        prev_key = Some(key_bytes);

        let live_value = decode_opt_value(payload, &mut pos)?;
        let change_count_u64 = read_uleb128(payload, &mut pos)?;
        let change_count = usize::try_from(change_count_u64).map_err(|_| {
            StoreError::Custom(format!("change count overflow: {change_count_u64}"))
        })?;
        let mut changes = Vec::with_capacity(change_count.min(1024));
        let mut prev_blk = start_block;
        for _ in 0..change_count {
            let delta = read_uleb128(payload, &mut pos)?;
            if delta == 0 {
                return Err(StoreError::Custom(
                    "zero block delta in columnar reverse-diff stream".into(),
                ));
            }
            let blk = prev_blk.checked_add(delta).ok_or_else(|| {
                StoreError::Custom("block number overflow in columnar stream".into())
            })?;
            if blk > end_block {
                return Err(StoreError::Custom(format!(
                    "decoded block {blk} exceeds stream end_block {end_block}"
                )));
            }
            let pre_val = decode_opt_value(payload, &mut pos)?;
            changes.push((blk, pre_val));
            prev_blk = blk;
            diff_entries += 1;
        }

        out.push(ReverseDiffKeyHistory {
            key: H256::from(key_bytes),
            live_value,
            changes,
        });
    }

    if pos != payload.len() {
        return Err(StoreError::Custom(format!(
            "trailing {} bytes inside columnar frame payload",
            payload.len() - pos
        )));
    }

    Ok((out, diff_entries))
}

fn push_frame(
    kind: u8,
    owner_account: Option<H256>,
    uncompressed: &[u8],
    compression: ColumnarCompression,
    out: &mut Vec<u8>,
) -> Result<(), StoreError> {
    let mut frame_hasher = Sha256::new();
    frame_hasher.update([kind]);
    if let Some(acct) = owner_account {
        frame_hasher.update(acct.as_bytes());
    }
    frame_hasher.update((uncompressed.len() as u64).to_le_bytes());
    frame_hasher.update(uncompressed);
    let frame_digest = frame_hasher.finalize();

    let encoded = match compression {
        ColumnarCompression::None => uncompressed.to_vec(),
        ColumnarCompression::Snappy => {
            let mut enc = snap::raw::Encoder::new();
            enc.compress_vec(uncompressed).map_err(|e| {
                StoreError::Custom(format!("snappy compression failed on columnar frame: {e}"))
            })?
        }
    };

    out.push(kind);
    if let Some(acct) = owner_account {
        out.extend_from_slice(acct.as_bytes());
    }
    out.extend_from_slice(&(uncompressed.len() as u32).to_le_bytes());
    out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    out.extend_from_slice(&frame_digest);
    out.extend_from_slice(&encoded);
    Ok(())
}

/// Encodes a complete [`ShardReverseHistory`] into a self-verifying key-grouped columnar wire
/// stream (`ETHXCOL1`).
pub fn encode_shard_columnar(
    history: &ShardReverseHistory,
    compression: ColumnarCompression,
) -> Result<(Vec<u8>, ColumnarStats), StoreError> {
    if history.shard >= 16 {
        return Err(StoreError::Custom(format!(
            "invalid columnar shard {} (must be 0..16)",
            history.shard
        )));
    }
    if history.end_block < history.start_block {
        return Err(StoreError::Custom(format!(
            "invalid columnar range {}..={}",
            history.start_block, history.end_block
        )));
    }

    let mut out = Vec::new();
    let frame_count = 1u32
        .checked_add(history.storages.len() as u32)
        .ok_or_else(|| StoreError::Custom("columnar frame count overflow".into()))?;

    out.extend_from_slice(COLUMNAR_MAGIC);
    out.extend_from_slice(&COLUMNAR_VERSION.to_le_bytes());
    out.push(history.shard);
    out.push(compression as u8);
    out.extend_from_slice(&history.start_block.to_le_bytes());
    out.extend_from_slice(&history.end_block.to_le_bytes());
    out.extend_from_slice(&frame_count.to_le_bytes());

    let mut uncompressed_total = 0u64;
    let mut total_diffs = 0u64;
    let mut total_slots = 0u64;

    let (acct_payload, acct_diffs) = encode_key_histories(
        &history.accounts,
        history.start_block,
        history.end_block,
        Some(history.shard),
    )?;
    uncompressed_total += acct_payload.len() as u64;
    total_diffs += acct_diffs;
    push_frame(
        FRAME_KIND_ACCOUNTS,
        None,
        &acct_payload,
        compression,
        &mut out,
    )?;

    for (&acct_hash, slots) in &history.storages {
        if (acct_hash.as_bytes()[0] >> 4) != history.shard {
            return Err(StoreError::Custom(format!(
                "storage account {acct_hash:#x} does not belong to shard {}",
                history.shard
            )));
        }
        let (slot_payload, slot_diffs) =
            encode_key_histories(slots, history.start_block, history.end_block, None)?;
        uncompressed_total += slot_payload.len() as u64;
        total_diffs += slot_diffs;
        total_slots += slots.len() as u64;
        push_frame(
            FRAME_KIND_STORAGE,
            Some(acct_hash),
            &slot_payload,
            compression,
            &mut out,
        )?;
    }

    // Stream-level SHA-256 footer over header + all frames.
    let stream_digest = Sha256::digest(&out);
    out.extend_from_slice(&stream_digest);

    let stats = ColumnarStats {
        shard: history.shard,
        accounts: history.accounts.len() as u64,
        storage_accounts: history.storages.len() as u64,
        storage_slots: total_slots,
        diff_entries: total_diffs,
        uncompressed_payload_bytes: uncompressed_total,
        wire_bytes: out.len() as u64,
    };
    Ok((out, stats))
}

/// Decodes and cryptographically verifies a columnar shard wire stream (`ETHXCOL1`).
pub fn decode_shard_columnar(
    wire: &[u8],
) -> Result<(ShardReverseHistory, ColumnarStats), StoreError> {
    if wire.len() < 8 + 2 + 1 + 1 + 8 + 8 + 4 + 32 {
        return Err(StoreError::Custom(
            "columnar wire stream shorter than minimum header + footer".into(),
        ));
    }
    let body_len = wire.len() - 32;
    let body = &wire[..body_len];
    let expected_footer = &wire[body_len..];
    let actual_footer = Sha256::digest(body);
    if actual_footer.as_slice() != expected_footer {
        return Err(StoreError::Custom(
            "columnar stream SHA-256 footer mismatch (corrupted or tampered stream)".into(),
        ));
    }

    let mut pos = 0usize;
    let magic = read_bytes(body, &mut pos, 8)?;
    if magic != COLUMNAR_MAGIC {
        return Err(StoreError::Custom(
            "invalid columnar stream magic header".into(),
        ));
    }
    let version = u16::from_le_bytes(
        read_bytes(body, &mut pos, 2)?
            .try_into()
            .map_err(|_| StoreError::Custom("failed to read version".into()))?,
    );
    if version != COLUMNAR_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported columnar stream version {version}"
        )));
    }
    let shard = read_bytes(body, &mut pos, 1)?[0];
    if shard >= 16 {
        return Err(StoreError::Custom(format!(
            "invalid columnar shard {shard}"
        )));
    }
    let compression = ColumnarCompression::from_byte(read_bytes(body, &mut pos, 1)?[0])?;
    let start_block = u64::from_le_bytes(
        read_bytes(body, &mut pos, 8)?
            .try_into()
            .map_err(|_| StoreError::Custom("failed to read start_block".into()))?,
    );
    let end_block = u64::from_le_bytes(
        read_bytes(body, &mut pos, 8)?
            .try_into()
            .map_err(|_| StoreError::Custom("failed to read end_block".into()))?,
    );
    if end_block < start_block {
        return Err(StoreError::Custom(format!(
            "invalid columnar stream block range {start_block}..={end_block}"
        )));
    }
    let frame_count = u32::from_le_bytes(
        read_bytes(body, &mut pos, 4)?
            .try_into()
            .map_err(|_| StoreError::Custom("failed to read frame_count".into()))?,
    );
    if frame_count == 0 {
        return Err(StoreError::Custom(
            "columnar stream missing mandatory accounts frame".into(),
        ));
    }

    let mut accounts: Option<Vec<ReverseDiffKeyHistory>> = None;
    let mut storages: BTreeMap<H256, Vec<ReverseDiffKeyHistory>> = BTreeMap::new();
    let mut prev_storage_acct: Option<H256> = None;
    let mut uncompressed_total = 0u64;
    let mut total_diffs = 0u64;
    let mut total_slots = 0u64;

    for frame_idx in 0..frame_count {
        let kind = read_bytes(body, &mut pos, 1)?[0];
        let owner_acct = match kind {
            FRAME_KIND_ACCOUNTS => {
                if frame_idx != 0 || accounts.is_some() {
                    return Err(StoreError::Custom(
                        "unexpected duplicate or misplaced accounts frame".into(),
                    ));
                }
                None
            }
            FRAME_KIND_STORAGE => {
                let raw_acct = read_bytes(body, &mut pos, 32)?;
                let acct = H256::from_slice(raw_acct);
                if (acct.as_bytes()[0] >> 4) != shard {
                    return Err(StoreError::Custom(format!(
                        "storage frame account {acct:#x} outside shard {shard}"
                    )));
                }
                if let Some(prev) = prev_storage_acct
                    && acct <= prev
                {
                    return Err(StoreError::Custom(format!(
                        "storage frames not strictly ascending: {acct:#x} after {prev:#x}"
                    )));
                }
                prev_storage_acct = Some(acct);
                Some(acct)
            }
            other => {
                return Err(StoreError::Custom(format!(
                    "unknown columnar frame kind {other}"
                )));
            }
        };

        let uncompressed_len = u32::from_le_bytes(
            read_bytes(body, &mut pos, 4)?
                .try_into()
                .map_err(|_| StoreError::Custom("failed to read uncompressed_len".into()))?,
        ) as usize;
        let encoded_len = u32::from_le_bytes(
            read_bytes(body, &mut pos, 4)?
                .try_into()
                .map_err(|_| StoreError::Custom("failed to read encoded_len".into()))?,
        ) as usize;
        let expected_frame_digest = read_bytes(body, &mut pos, 32)?;
        let encoded = read_bytes(body, &mut pos, encoded_len)?;

        let uncompressed = match compression {
            ColumnarCompression::None => {
                if encoded.len() != uncompressed_len {
                    return Err(StoreError::Custom(format!(
                        "raw frame length {} != declared {uncompressed_len}",
                        encoded.len()
                    )));
                }
                encoded.to_vec()
            }
            ColumnarCompression::Snappy => {
                let mut dec = snap::raw::Decoder::new();
                let decoded = dec.decompress_vec(encoded).map_err(|e| {
                    StoreError::Custom(format!("snappy decompression failed on frame: {e}"))
                })?;
                if decoded.len() != uncompressed_len {
                    return Err(StoreError::Custom(format!(
                        "decompressed frame length {} != declared {uncompressed_len}",
                        decoded.len()
                    )));
                }
                decoded
            }
        };

        let mut frame_hasher = Sha256::new();
        frame_hasher.update([kind]);
        if let Some(acct) = owner_acct {
            frame_hasher.update(acct.as_bytes());
        }
        frame_hasher.update((uncompressed.len() as u64).to_le_bytes());
        frame_hasher.update(&uncompressed);
        let actual_frame_digest = frame_hasher.finalize();
        if actual_frame_digest.as_slice() != expected_frame_digest {
            return Err(StoreError::Custom(format!(
                "columnar frame {frame_idx} SHA-256 mismatch"
            )));
        }
        uncompressed_total += uncompressed.len() as u64;

        match owner_acct {
            None => {
                let (decoded_accts, diffs) =
                    decode_key_histories(&uncompressed, start_block, end_block, Some(shard))?;
                total_diffs += diffs;
                accounts = Some(decoded_accts);
            }
            Some(acct) => {
                let (decoded_slots, diffs) =
                    decode_key_histories(&uncompressed, start_block, end_block, None)?;
                total_diffs += diffs;
                total_slots += decoded_slots.len() as u64;
                storages.insert(acct, decoded_slots);
            }
        }
    }

    if pos != body.len() {
        return Err(StoreError::Custom(format!(
            "trailing {} bytes after final columnar frame",
            body.len() - pos
        )));
    }

    let accounts = accounts
        .ok_or_else(|| StoreError::Custom("columnar stream ended without accounts frame".into()))?;
    let stats = ColumnarStats {
        shard,
        accounts: accounts.len() as u64,
        storage_accounts: storages.len() as u64,
        storage_slots: total_slots,
        diff_entries: total_diffs,
        uncompressed_payload_bytes: uncompressed_total,
        wire_bytes: wire.len() as u64,
    };
    Ok((
        ShardReverseHistory {
            shard,
            start_block,
            end_block,
            accounts,
            storages,
        },
        stats,
    ))
}

/// `(key, value)` pairs in strictly ascending key order.
pub type SortedKvEntries = Vec<(Vec<u8>, Vec<u8>)>;

/// Converts a verified [`ShardReverseHistory`] into strictly sorted `(key, value)` pairs matching
/// `ethrex-archive`'s compact Layout-2 `account_history` (`36 B` key) and `storage_history`
/// (`68 B` key) layout (ready for direct `SstFileWriter` bulk ingestion without intermediate
/// memtable writes).
pub fn emit_sorted_archive_kv_entries(
    history: &ShardReverseHistory,
) -> Result<(SortedKvEntries, SortedKvEntries), StoreError> {
    let mut acct_kv = Vec::new();
    for acct in &history.accounts {
        for &(blk, ref pre_val) in &acct.changes {
            let blk_u32 = u32::try_from(blk).map_err(|_| {
                StoreError::Custom(format!("block {blk} exceeds Layout-2 u32 limit"))
            })?;
            let mut key = Vec::with_capacity(36);
            key.extend_from_slice(acct.key.as_bytes());
            key.extend_from_slice(&blk_u32.to_be_bytes());
            let val = match pre_val {
                Some(bytes) => {
                    let mut v = Vec::with_capacity(1 + bytes.len());
                    v.push(0x01);
                    v.extend_from_slice(bytes);
                    v
                }
                None => vec![0x00],
            };
            acct_kv.push((key, val));
        }
    }
    acct_kv.sort_by(|a, b| a.0.cmp(&b.0));

    let mut storage_kv = Vec::new();
    for (&acct_hash, slots) in &history.storages {
        for slot in slots {
            for &(blk, ref pre_val) in &slot.changes {
                let blk_u32 = u32::try_from(blk).map_err(|_| {
                    StoreError::Custom(format!("block {blk} exceeds Layout-2 u32 limit"))
                })?;
                let mut key = Vec::with_capacity(68);
                key.extend_from_slice(acct_hash.as_bytes());
                key.extend_from_slice(slot.key.as_bytes());
                key.extend_from_slice(&blk_u32.to_be_bytes());
                let val = match pre_val {
                    Some(bytes) => {
                        let mut v = Vec::with_capacity(1 + bytes.len());
                        v.push(0x01);
                        v.extend_from_slice(bytes);
                        v
                    }
                    None => vec![0x00],
                };
                storage_kv.push((key, val));
            }
        }
    }
    storage_kv.sort_by(|a, b| a.0.cmp(&b.0));

    Ok((acct_kv, storage_kv))
}
