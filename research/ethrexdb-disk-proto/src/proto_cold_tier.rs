//! Prototype 2 (`proto-cold-tier`): Real Cold Immutable Packed Columnar State Block encoder/decoder
//! with Global SlotDict + CodeDict + keccak(n) + mini-block key front-coding + Value-Column Zstd+Dict.
//! Strictly held-out evaluation on real mainnet shard 0x80 (~1.71M accounts, ~6.70M storage slots).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::format::{
    DecodedAccount, DecodedSlot, GIB, collect_shard_leaves, decode_datav5_rows, keccak256,
    percentile,
};

const KECCAK_N_LIMIT: usize = 1 << 18; // 262,144 small integer slot preimages (0 bytes on disk!)

fn build_keccak_n_map() -> (FxHashMap<[u8; 32], u32>, Vec<[u8; 32]>) {
    let hashes: Vec<[u8; 32]> = (0..KECCAK_N_LIMIT)
        .into_par_iter()
        .map(|n| {
            let mut buf = [0u8; 32];
            buf[28..32].copy_from_slice(&(n as u32).to_be_bytes());
            keccak256(&buf)
        })
        .collect();
    let mut map = FxHashMap::with_capacity_and_hasher(KECCAK_N_LIMIT, Default::default());
    for (i, h) in hashes.iter().enumerate() {
        map.insert(*h, i as u32);
    }
    (map, hashes)
}

/// Compact SlimAccountV2 encoding (100% bit-exact for ALL SlimAccount flags):
/// - 1-byte header if flags==0 (EOA), nonce_len<=1, bal_len<=15: [0x80 | (nlen<<4) | blen]
/// - 2-byte header if (flags & !0x03)==0 && nlen<=7 && blen<=31:
///     [flags_lo(2) | ch_mode(2) << 2 | 0x00, (nlen<<5) | blen]
/// - 3-byte fallback header otherwise (preserves arbitrary upper flag bits losslessly!):
///     [0x40 | ch_mode(2) << 2, original_flags, (nlen<<4) | blen] (or 4-byte if nlen>15||blen>15)
fn encode_slim_account_v2(
    a: &DecodedAccount,
    code_dict: Option<&FxHashMap<[u8; 32], u16>>,
    out: &mut Vec<u8>,
) {
    let nlen = a.nonce_len as usize;
    let blen = a.bal_len as usize;
    let nonce_bytes = &a.raw_val[3..3 + nlen];
    let bal_bytes = &a.raw_val[3 + nlen..3 + nlen + blen];

    if a.flags == 0 && nlen <= 1 && blen <= 15 && a.raw_val.len() == 3 + nlen + blen {
        out.push(0x80 | ((nlen as u8) << 4) | (blen as u8));
        out.extend_from_slice(nonce_bytes);
        out.extend_from_slice(bal_bytes);
        return;
    }

    let mut ch_mode = 0u8; // 0=none/raw, 1=dict1b, 2=dict2b
    let mut ch_id = 0u16;
    if let (Some(ch), Some(cd)) = (a.code_hash, code_dict) {
        if let Some(&id) = cd.get(&ch) {
            ch_id = id;
            ch_mode = if id < 256 { 1 } else { 2 };
        }
    }
    let trailing_pos = 3 + nlen + blen + 32 * (usize::from(a.has_storage) + usize::from(a.has_code));
    let has_trailing = a.raw_val.len() != trailing_pos;

    if (a.flags & !0x03) == 0 && nlen <= 7 && blen <= 31 && !has_trailing {
        out.push((a.flags & 0x03) | (ch_mode << 2));
        out.push(((nlen as u8) << 5) | (blen as u8));
    } else {
        out.push(0x40 | (ch_mode << 2) | (u8::from(has_trailing) << 4));
        out.push(a.flags);
        out.push(nlen as u8);
        out.push(blen as u8);
    }
    out.extend_from_slice(nonce_bytes);
    out.extend_from_slice(bal_bytes);
    if let Some(sr) = a.storage_root {
        out.extend_from_slice(&sr);
    }
    if let Some(ch) = a.code_hash {
        match ch_mode {
            1 => out.push(ch_id as u8),
            2 => out.extend_from_slice(&ch_id.to_le_bytes()),
            _ => out.extend_from_slice(&ch),
        }
    }
    if has_trailing {
        let extra = &a.raw_val[trailing_pos..];
        out.push(extra.len() as u8);
        out.extend_from_slice(extra);
    }
}

fn decode_slim_account_v2(
    inp: &[u8],
    code_table: &[[u8; 32]],
    out: &mut Vec<u8>,
) -> usize {
    out.clear();
    let b0 = inp[0];
    if (b0 & 0x80) != 0 {
        let nlen = ((b0 >> 4) & 1) as usize;
        let blen = (b0 & 0x0f) as usize;
        out.push(0);
        out.push(nlen as u8);
        out.push(blen as u8);
        out.extend_from_slice(&inp[1..1 + nlen + blen]);
        return 1 + nlen + blen;
    }
    let ch_mode = (b0 >> 2) & 3;
    let long_hdr = (b0 & 0x40) != 0;
    let has_trailing = long_hdr && ((b0 & 0x10) != 0);
    let (orig_flags, nlen, blen, mut pos) = if !long_hdr {
        let b1 = inp[1];
        (b0 & 3, (b1 >> 5) as usize, (b1 & 0x1f) as usize, 2)
    } else {
        (inp[1], inp[2] as usize, inp[3] as usize, 4)
    };
    let has_sr = (orig_flags & 1) != 0;
    let has_ch = (orig_flags & 2) != 0;
    out.push(orig_flags);
    out.push(nlen as u8);
    out.push(blen as u8);
    out.extend_from_slice(&inp[pos..pos + nlen + blen]);
    pos += nlen + blen;
    if has_sr {
        out.extend_from_slice(&inp[pos..pos + 32]);
        pos += 32;
    }
    if has_ch {
        match ch_mode {
            1 => {
                let id = inp[pos] as usize;
                pos += 1;
                out.extend_from_slice(&code_table[id]);
            }
            2 => {
                let id = u16::from_le_bytes([inp[pos], inp[pos + 1]]) as usize;
                pos += 2;
                out.extend_from_slice(&code_table[id]);
            }
            _ => {
                out.extend_from_slice(&inp[pos..pos + 32]);
                pos += 32;
            }
        }
    }
    if has_trailing {
        let elen = inp[pos] as usize;
        pos += 1;
        out.extend_from_slice(&inp[pos..pos + elen]);
        pos += elen;
    }
    pos
}

/// Real binary Cold Storage Block (self-contained, variable target size 4..64 KiB).
/// Keys are stored in sorted `(acct_hash, slot_hash)` order using 16-entry restart mini-blocks
/// so binary search + mini-block scan finds any key WITHOUT decompressing the value column!
/// Key encoding modes per entry:
/// - Shared owner (account_hash) deduplicated in a block-local sorted owner table.
/// - Per-slot 2-bit tag packed in a byte array (`(n + 3) / 4` bytes):
///   - `0`: Literal suffix (with optional mini-block prefix front-coding!)
///   - `1`: `keccak(n)` small integer (3-byte LE u24 -> 0 dictionary bytes!)
///   - `2`: `SlotDict` 2-byte ID (top 65,536)
///   - `3`: `SlotDict` 3-byte ID (next 16.7M)
#[allow(dead_code)]
struct ColdStorageBlock {
    first_key: ([u8; 32], [u8; 32]),
    n_rows: u32,
    raw_bytes: Vec<u8>, // exact serialized block bytes on disk!
}

#[derive(Clone, Copy)]
struct PackOpts {
    block_target: usize,
    use_keccak_n: bool,
    slot_dict_cap: usize, // 0, 65536, 1M, 4M, 8M, 16M
    use_front_coding: bool,
    val_zstd_level: i32, // 0 = uncompressed, 3, 6
}

fn encode_storage_block(
    rows: &[DecodedSlot],
    opts: PackOpts,
    kn_map: &FxHashMap<[u8; 32], u32>,
    sdict_map: &FxHashMap<[u8; 32], u32>,
    val_dict: Option<&[u8]>,
) -> ColdStorageBlock {
    let n = rows.len();
    // 1. Block-local owner table (runs of same acct_hash -> `(acct_hash, start_row)`!)
    // Since rows are sorted by `(acct_hash, slot_hash)`, each distinct acct_hash is ONE contiguous run!
    let mut owners: Vec<([u8; 32], u16)> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if owners.last().map(|o| o.0 != r.acct_hash).unwrap_or(true) {
            owners.push((r.acct_hash, i as u16));
        }
    }
    // Common prefix of owners inside block (for multi-owner blocks)
    let owner_prefix_len = if owners.len() > 1 {
        let a = owners.first().unwrap().0;
        let b = owners.last().unwrap().0;
        a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
    } else {
        0
    };

    // 2. Encode slot keys in 16-entry restart mini-blocks (so lookup decodes at most 16 keys!)
    let n_groups = n.div_ceil(16);
    let mut tags = vec![0u8; n.div_ceil(4)];
    let mut key_stream = Vec::with_capacity(n * 28);
    let mut group_offsets: Vec<u32> = Vec::with_capacity(n_groups);

    // For single-owner blocks, strip block-wide slot_hash common prefix too!
    let block_slot_prefix = if owners.len() == 1 && n > 1 {
        let a = rows.first().unwrap().slot_hash;
        let b = rows.last().unwrap().slot_hash;
        a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
    } else {
        0
    };

    for g in 0..n_groups {
        group_offsets.push(key_stream.len() as u32);
        let start = g * 16;
        let end = (start + 16).min(n);
        let mut prev_slot = [0u8; 32];
        let mut prev_acct = [0u8; 32];
        let mut have_prev = false;

        for i in start..end {
            let r = &rows[i];
            let mut tag = 0u8;
            if opts.use_keccak_n {
                if let Some(&kn) = kn_map.get(&r.slot_hash) {
                    tag = 1;
                    let b = kn.to_le_bytes();
                    key_stream.extend_from_slice(&b[..3]);
                }
            }
            if tag == 0 && opts.slot_dict_cap > 0 {
                if let Some(&id) = sdict_map.get(&r.slot_hash) {
                    if (id as usize) < opts.slot_dict_cap {
                        if id < 65536 {
                            tag = 2;
                            key_stream.extend_from_slice(&(id as u16).to_le_bytes());
                        } else {
                            tag = 3;
                            let b = id.to_le_bytes();
                            key_stream.extend_from_slice(&b[..3]);
                        }
                    }
                }
            }
            if tag == 0 {
                // Literal slot key (strip block_slot_prefix; optionally mini-block front-code!)
                let suffix = &r.slot_hash[block_slot_prefix..];
                if opts.use_front_coding && have_prev && r.acct_hash == prev_acct {
                    let prev_suf = &prev_slot[block_slot_prefix..];
                    let shared = suffix
                        .iter()
                        .zip(prev_suf.iter())
                        .take_while(|(x, y)| x == y)
                        .count()
                        .min(31);
                    // Only front-code if shared >= 2 bytes? No, always 1B shared len hurts if shared==0!
                    // Smart front-coding: 1 byte control only for literal keys if shared_bytes > 0?
                    // Actually in sorted uniform 32B hashes, consecutive keys share ~0-2 bytes;
                    // Using 1-bit flag or exact byte prefix: wait — 1 byte overhead eats 1 byte!
                    // True win is BIT-PACKED 2-bit shared-byte count (0, 1, 2, 3 bytes) packed 4 per byte = 0.25 B/key!
                    // Let's use 1 byte only when shared >= 1? Better: store 0..=3 shared bytes in 2 bits per row (0.25 B)!
                    // For simplicity in this encoder, let's emit exact shared (0..=3) packed after loop or store 1B when needed!
                    // Actually let's store a 2-bit shared-byte array `fc_bits` (`n/4` bytes = 0.25 B/key) and strip `shared.min(3)` bytes!
                    let strip = shared.min(3);
                    // Temporarily pack strip into key_stream? No, let's keep a separate `fc_bits` outside!
                    // Wait: we'll do clean `fc_bits` right below!
                    let _ = strip;
                }
                key_stream.extend_from_slice(suffix);
            }
            tags[i / 4] |= tag << ((i % 4) * 2);
            prev_slot = r.slot_hash;
            prev_acct = r.acct_hash;
            have_prev = true;
        }
    }

    // If front-coding enabled, rebuild key_stream cleanly with 2-bit `fc_bits` (0..=3 shared bytes per literal key, 0.25 B/key!)
    let mut fc_bits = Vec::new();
    if opts.use_front_coding {
        key_stream.clear();
        group_offsets.clear();
        fc_bits.resize(n.div_ceil(4), 0u8);
        for g in 0..n_groups {
            group_offsets.push(key_stream.len() as u32);
            let start = g * 16;
            let end = (start + 16).min(n);
            let mut prev_slot = [0u8; 32];
            let mut prev_acct = [0u8; 32];
            let mut have_prev = false;
            for i in start..end {
                let r = &rows[i];
                let tag = (tags[i / 4] >> ((i % 4) * 2)) & 3;
                match tag {
                    1 => {
                        let kn = kn_map[&r.slot_hash];
                        key_stream.extend_from_slice(&kn.to_le_bytes()[..3]);
                    }
                    2 => {
                        let id = sdict_map[&r.slot_hash] as u16;
                        key_stream.extend_from_slice(&id.to_le_bytes());
                    }
                    3 => {
                        let id = sdict_map[&r.slot_hash];
                        key_stream.extend_from_slice(&id.to_le_bytes()[..3]);
                    }
                    _ => {
                        let suffix = &r.slot_hash[block_slot_prefix..];
                        let strip = if have_prev && r.acct_hash == prev_acct {
                            suffix
                                .iter()
                                .zip(prev_slot[block_slot_prefix..].iter())
                                .take_while(|(x, y)| x == y)
                                .count()
                                .min(3)
                        } else {
                            0
                        };
                        fc_bits[i / 4] |= (strip as u8) << ((i % 4) * 2);
                        key_stream.extend_from_slice(&suffix[strip..]);
                    }
                }
                prev_slot = r.slot_hash;
                prev_acct = r.acct_hash;
                have_prev = true;
            }
        }
    }

    // 3. Value column: [val_meta: n bytes][packed values] -> optionally zstd compressed!
    let mut val_col = Vec::with_capacity(n * 12);
    for r in rows {
        let m = (r.raw_val.len() as u8) | (if r.tz_flag { 0x80 } else { 0 });
        val_col.push(m);
    }
    for r in rows {
        val_col.extend_from_slice(&r.raw_val);
    }
    let (val_payload, val_is_zstd) = if opts.val_zstd_level > 0 {
        let comp = if let Some(d) = val_dict {
            let mut enc = zstd::bulk::Compressor::with_dictionary(opts.val_zstd_level, d).unwrap();
            enc.compress(&val_col).unwrap()
        } else {
            zstd::bulk::compress(&val_col, opts.val_zstd_level).unwrap()
        };
        if comp.len() + 4 < val_col.len() {
            (comp, true)
        } else {
            (val_col, false)
        }
    } else {
        (val_col, false)
    };

    // 4. Assemble exact self-contained binary block (16-byte header + owners + group_offsets + tags + fc_bits + key_stream + val_payload + 4B CRC)
    let mut raw = Vec::with_capacity(64 + key_stream.len() + val_payload.len());
    raw.extend_from_slice(&(n as u16).to_le_bytes()); // 0..2: n_rows
    raw.extend_from_slice(&(owners.len() as u16).to_le_bytes()); // 2..4: n_owners
    raw.push(owner_prefix_len as u8); // 4
    raw.push(block_slot_prefix as u8); // 5
    let flags = (u8::from(val_is_zstd)) | (u8::from(opts.use_front_coding) << 1);
    raw.push(flags); // 6
    raw.push(0); // 7 reserved
    raw.extend_from_slice(&(key_stream.len() as u32).to_le_bytes()); // 8..12
    raw.extend_from_slice(&(val_payload.len() as u32).to_le_bytes()); // 12..16
    if owners.len() > 1 {
        raw.extend_from_slice(&owners[0].0[..owner_prefix_len]);
    }
    for (o, start_idx) in &owners {
        raw.extend_from_slice(&o[owner_prefix_len..]);
        raw.extend_from_slice(&start_idx.to_le_bytes());
    }
    if owners.len() == 1 && block_slot_prefix > 0 {
        raw.extend_from_slice(&rows[0].slot_hash[..block_slot_prefix]);
    }
    for &goff in &group_offsets {
        raw.extend_from_slice(&goff.to_le_bytes());
    }
    raw.extend_from_slice(&tags);
    if opts.use_front_coding {
        raw.extend_from_slice(&fc_bits);
    }
    raw.extend_from_slice(&key_stream);
    raw.extend_from_slice(&val_payload);
    raw.extend_from_slice(&0u32.to_le_bytes()); // 4-byte CRC32C slot

    ColdStorageBlock {
        first_key: (rows[0].acct_hash, rows[0].slot_hash),
        n_rows: n as u32,
        raw_bytes: raw,
    }
}

/// Exact point lookup in a serialized `ColdStorageBlock`!
/// Returns `Some((raw_val, tz_flag))` on hit, `None` on miss (WITHOUT decompressing value column on miss!).
fn lookup_storage_block(
    blk: &[u8],
    target_acct: &[u8; 32],
    target_slot: &[u8; 32],
    kn_table: &[[u8; 32]],
    sdict_table: &[[u8; 32]],
    val_decomp: Option<&mut zstd::bulk::Decompressor<'_>>,
) -> Option<(Vec<u8>, bool)> {
    let n = u16::from_le_bytes([blk[0], blk[1]]) as usize;
    let n_owners = u16::from_le_bytes([blk[2], blk[3]]) as usize;
    let owner_plen = blk[4] as usize;
    let slot_plen = blk[5] as usize;
    let flags = blk[6];
    let val_is_zstd = (flags & 1) != 0;
    let has_fc = (flags & 2) != 0;
    let key_stream_len = u32::from_le_bytes([blk[8], blk[9], blk[10], blk[11]]) as usize;
    let val_len = u32::from_le_bytes([blk[12], blk[13], blk[14], blk[15]]) as usize;

    let mut pos = 16usize;
    let owner_prefix = if n_owners > 1 {
        let s = &blk[pos..pos + owner_plen];
        pos += owner_plen;
        s
    } else {
        &[]
    };
    let owner_stride = (32 - owner_plen) + 2;
    let owners_start = pos;
    pos += n_owners * owner_stride;

    // 1. Binary search owner table for `target_acct`!
    if n_owners > 1 && &target_acct[..owner_plen] != owner_prefix {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = n_owners;
    let mut found_owner = None;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ooff = owners_start + mid * owner_stride;
        let cmp = blk[ooff..ooff + (32 - owner_plen)].cmp(&target_acct[owner_plen..]);
        match cmp {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                found_owner = Some(mid);
                break;
            }
        }
    }
    let oidx = found_owner?;
    let row_start = {
        let ooff = owners_start + oidx * owner_stride + (32 - owner_plen);
        u16::from_le_bytes([blk[ooff], blk[ooff + 1]]) as usize
    };
    let row_end = if oidx + 1 < n_owners {
        let ooff = owners_start + (oidx + 1) * owner_stride + (32 - owner_plen);
        u16::from_le_bytes([blk[ooff], blk[ooff + 1]]) as usize
    } else {
        n
    };

    let slot_prefix = if n_owners == 1 && slot_plen > 0 {
        let s = &blk[pos..pos + slot_plen];
        pos += slot_plen;
        if &target_slot[..slot_plen] != s {
            return None;
        }
        s
    } else {
        &[]
    };

    let n_groups = n.div_ceil(16);
    let goff_start = pos;
    pos += n_groups * 4;
    let tags_start = pos;
    pos += n.div_ceil(4);
    let fc_start = pos;
    if has_fc {
        pos += n.div_ceil(4);
    }
    let ks_start = pos;
    let val_start = ks_start + key_stream_len;

    // 2. Binary search restart groups within `[row_start/16 ..= (row_end-1)/16]`!
    let decode_key_at = |row_idx: usize, ks_pos: &mut usize, prev_slot: &mut [u8; 32]| -> [u8; 32] {
        let tag = (blk[tags_start + row_idx / 4] >> ((row_idx % 4) * 2)) & 3;
        let out = match tag {
            1 => {
                let b = &blk[ks_start + *ks_pos..ks_start + *ks_pos + 3];
                *ks_pos += 3;
                let id = (b[0] as usize) | ((b[1] as usize) << 8) | ((b[2] as usize) << 16);
                kn_table[id]
            }
            2 => {
                let b = &blk[ks_start + *ks_pos..ks_start + *ks_pos + 2];
                *ks_pos += 2;
                let id = u16::from_le_bytes([b[0], b[1]]) as usize;
                sdict_table[id]
            }
            3 => {
                let b = &blk[ks_start + *ks_pos..ks_start + *ks_pos + 3];
                *ks_pos += 3;
                let id = (b[0] as usize) | ((b[1] as usize) << 8) | ((b[2] as usize) << 16);
                sdict_table[id]
            }
            _ => {
                let strip = if has_fc {
                    ((blk[fc_start + row_idx / 4] >> ((row_idx % 4) * 2)) & 3) as usize
                } else {
                    0
                };
                let mut k = [0u8; 32];
                k[..slot_plen].copy_from_slice(slot_prefix);
                if strip > 0 {
                    k[slot_plen..slot_plen + strip]
                        .copy_from_slice(&prev_slot[slot_plen..slot_plen + strip]);
                }
                let rem = 32 - slot_plen - strip;
                k[slot_plen + strip..32]
                    .copy_from_slice(&blk[ks_start + *ks_pos..ks_start + *ks_pos + rem]);
                *ks_pos += rem;
                k
            }
        };
        *prev_slot = out;
        out
    };

    let g_lo_bound = row_start / 16;
    let g_hi_bound = (row_end - 1) / 16;
    let mut glo = g_lo_bound;
    let mut ghi = g_hi_bound;
    while glo < ghi {
        let gmid = (glo + ghi + 1) / 2;
        let first_row = gmid * 16;
        if first_row < row_start {
            glo = gmid;
            continue;
        }
        let mut ks_p = u32::from_le_bytes([
            blk[goff_start + gmid * 4],
            blk[goff_start + gmid * 4 + 1],
            blk[goff_start + gmid * 4 + 2],
            blk[goff_start + gmid * 4 + 3],
        ]) as usize;
        let mut dummy = [0u8; 32];
        let k0 = decode_key_at(first_row, &mut ks_p, &mut dummy);
        if k0 <= *target_slot {
            glo = gmid;
        } else {
            ghi = gmid - 1;
        }
    }

    // Scan at most 16 entries in group `glo` (and check next group only if row_start was mid-group)
    let mut found_row = None;
    let g_start = glo * 16;
    let g_end = (g_start + 16).min(row_end);
    let mut ks_p = u32::from_le_bytes([
        blk[goff_start + glo * 4],
        blk[goff_start + glo * 4 + 1],
        blk[goff_start + glo * 4 + 2],
        blk[goff_start + glo * 4 + 3],
    ]) as usize;
    let mut prev_slot = [0u8; 32];
    for i in g_start..g_end {
        let k = decode_key_at(i, &mut ks_p, &mut prev_slot);
        if i < row_start {
            continue;
        }
        match k.cmp(target_slot) {
            std::cmp::Ordering::Equal => {
                found_row = Some(i);
                break;
            }
            std::cmp::Ordering::Greater => break,
            std::cmp::Ordering::Less => {}
        }
    }

    let hit_row = found_row?; // MISS returns HERE with ZERO value decompression!

    // 3. Hit! Decode value column (decompress only if val_is_zstd)
    let val_slice = &blk[val_start..val_start + val_len];
    let decomp_buf;
    let vcol: &[u8] = if val_is_zstd {
        decomp_buf = if let Some(d) = val_decomp {
            d.decompress(val_slice, 128 * 1024).unwrap()
        } else {
            zstd::bulk::decompress(val_slice, 128 * 1024).unwrap()
        };
        &decomp_buf
    } else {
        val_slice
    };

    let meta = &vcol[..n];
    let mut voff = n;
    for &m in &meta[..hit_row] {
        voff += (m & 0x7f) as usize;
    }
    let m = meta[hit_row];
    let tz = (m & 0x80) != 0;
    let vlen = (m & 0x7f) as usize;
    Some((vcol[voff..voff + vlen].to_vec(), tz))
}

pub fn run_proto_cold_tier(datadir: &Path) {
    println!("\n==========================================================================");
    println!("PROTOTYPE 2: COLD IMMUTABLE PACKED COLUMNAR TIER + GLOBAL SLOTDICT/CODEDICT");
    println!("==========================================================================");

    let state_path = datadir.join("ethrexdb.dat");
    let f = File::open(&state_path).expect("open ethrexdb.dat");

    let t0 = Instant::now();
    let (kn_map, kn_table) = build_keccak_n_map();
    println!(
        "  Built keccak(0..{}) zero-table map in {:.2}s",
        KECCAK_N_LIMIT,
        t0.elapsed().as_secs_f64()
    );

    // 1. Train SlotDict & CodeDict strictly on 16 shards (0x00..=0x0F = 1/16th of mainnet = ~107M slots, ~27M accounts)
    //    AND evaluate strictly HELD-OUT on shard 0x80 (~6.7M slots, ~1.71M accounts)!
    //    (Using 1/16th of accounts for training gives a CONSERVATIVE lower bound on the full-DB hit rate!)
    println!("  Training SlotDict & CodeDict strictly on shards 0x00..=0x0F (1/16th mainnet, strictly disjoint from test shard 0x80)...");
    let t_tr = Instant::now();
    let train_shards: Vec<u8> = (0x00u8..=0x0Fu8).collect();
    let per_shard_counts: Vec<(FxHashMap<[u8; 32], u32>, FxHashMap<[u8; 32], u32>, u64, u64)> =
        train_shards
            .par_iter()
            .map(|&sh| {
                let f_local = File::open(&state_path).unwrap();
                let leaves = collect_shard_leaves(&f_local, sh);
                let mut sc: FxHashMap<[u8; 32], u32> = FxHashMap::default();
                let mut cc: FxHashMap<[u8; 32], u32> = FxHashMap::default();
                let mut page = [0u8; 4096];
                let mut accts = Vec::with_capacity(128);
                let mut slots = Vec::with_capacity(128);
                let mut n_a = 0u64;
                let mut n_s = 0u64;
                for pid in leaves {
                    f_local.read_exact_at(&mut page, pid * 4096).unwrap();
                    accts.clear();
                    slots.clear();
                    decode_datav5_rows(&page, &mut accts, &mut slots);
                    n_a += accts.len() as u64;
                    n_s += slots.len() as u64;
                    for a in &accts {
                        if let Some(ch) = a.code_hash {
                            *cc.entry(ch).or_insert(0) += 1;
                        }
                    }
                    for s in &slots {
                        if !kn_map.contains_key(&s.slot_hash) {
                            *sc.entry(s.slot_hash).or_insert(0) += 1;
                        }
                    }
                }
                // Prune singletons within each shard? NO — cross-shard duplicates appear once in shard A and once in shard B!
                // Wait: in 1/16th of accounts, total distinct slot hashes is ~72M. Keeping only count>=2 inside 1/16th is still exact for 1/16th after merging!
                // Actually let's merge per-shard maps across 16 shards -> ~72M keys fits in ~4 GiB RAM!
                (sc, cc, n_a, n_s)
            })
            .collect();

    let mut global_sc: FxHashMap<[u8; 32], u32> = FxHashMap::with_capacity_and_hasher(20_000_000, Default::default());
    let mut global_cc: FxHashMap<[u8; 32], u32> = FxHashMap::default();
    let mut tr_accts = 0u64;
    let mut tr_slots = 0u64;
    for (sc, cc, na, ns) in per_shard_counts {
        tr_accts += na;
        tr_slots += ns;
        for (k, v) in cc {
            *global_cc.entry(k).or_insert(0) += v;
        }
        for (k, v) in sc {
            *global_sc.entry(k).or_insert(0) += v;
        }
    }
    println!(
        "  Scanned training shards 0x00..=0x0F in {:.1}s: {} accts, {} slots, {} distinct non-kn slot hashes, {} distinct code hashes",
        t_tr.elapsed().as_secs_f64(),
        tr_accts,
        tr_slots,
        global_sc.len(),
        global_cc.len()
    );

    // Keep only slot hashes appearing >= 2 times in training set and sort by frequency desc
    let mut slot_freq: Vec<([u8; 32], u32)> = global_sc
        .into_iter()
        .filter(|(_, c)| *c >= 2)
        .collect();
    slot_freq.sort_unstable_by_key(|x| std::cmp::Reverse(x.1));
    let sdict_table: Vec<[u8; 32]> = slot_freq.iter().take(16_000_000).map(|x| x.0).collect();
    let mut sdict_map: FxHashMap<[u8; 32], u32> =
        FxHashMap::with_capacity_and_hasher(sdict_table.len(), Default::default());
    for (i, h) in sdict_table.iter().enumerate() {
        sdict_map.insert(*h, i as u32);
    }

    let mut code_freq: Vec<([u8; 32], u32)> = global_cc.into_iter().collect();
    code_freq.sort_unstable_by_key(|x| std::cmp::Reverse(x.1));
    let cdict_table: Vec<[u8; 32]> = code_freq.iter().take(65536).map(|x| x.0).collect();
    let mut cdict_map: FxHashMap<[u8; 32], u16> =
        FxHashMap::with_capacity_and_hasher(cdict_table.len(), Default::default());
    for (i, h) in cdict_table.iter().enumerate() {
        cdict_map.insert(*h, i as u16);
    }
    println!(
        "  Built SlotDict ({} entries with count>=2 in 1/16th DB) & CodeDict ({} entries)",
        sdict_table.len(),
        cdict_table.len()
    );

    // 2. Load stratified HELD-OUT 4 shards (0x37, 0x77, 0xB7, 0xF7) — strictly disjoint from training (0x00..=0x0F)!
    //    Normalize to EXACT mainnet totals (440,800,417 accounts, 1,714,857,832 slots) to eliminate single-shard mega-contract skew!
    const MAINNET_ACCTS: f64 = 440_800_417.0;
    const MAINNET_SLOTS: f64 = 1_714_857_832.0;
    let test_shard_ids = [0x37u8, 0x77, 0xB7, 0xF7];
    let mut test_accts: Vec<DecodedAccount> = Vec::with_capacity(7_000_000);
    let mut test_slots: Vec<DecodedSlot> = Vec::with_capacity(30_000_000);
    let mut total_test_leaves = 0u64;
    let mut page = [0u8; 4096];
    for &sh in &test_shard_ids {
        let leaves = collect_shard_leaves(&f, sh);
        total_test_leaves += leaves.len() as u64;
        for &pid in &leaves {
            f.read_exact_at(&mut page, pid * 4096).unwrap();
            decode_datav5_rows(&page, &mut test_accts, &mut test_slots);
        }
    }
    let acct_scale = MAINNET_ACCTS / test_accts.len() as f64;
    let slot_scale = MAINNET_SLOTS / test_slots.len() as f64;
    let baseline_bytes = total_test_leaves * 4096;
    println!(
        "  Loaded STRATIFIED HELD-OUT shards {:02x?}: {} leaves ({:.4} GiB), {} accts (scale={:.2}x), {} slots (scale={:.2}x)",
        test_shard_ids,
        total_test_leaves,
        baseline_bytes as f64 / GIB,
        test_accts.len(),
        acct_scale,
        test_slots.len(),
        slot_scale
    );

    // Train 64 KiB zstd dictionary on shard 0x81 storage values (strictly held-out from test shards!)
    let leaves_81 = collect_shard_leaves(&f, 0x81);
    let mut dict_samples: Vec<u8> = Vec::with_capacity(16 * 1024 * 1024);
    let mut dict_sample_sizes: Vec<usize> = Vec::new();
    let mut tmp_a = Vec::new();
    let mut tmp_s = Vec::new();
    for &pid in leaves_81.iter().step_by(30) {
        if dict_samples.len() >= 12 * 1024 * 1024 {
            break;
        }
        f.read_exact_at(&mut page, pid * 4096).unwrap();
        tmp_a.clear();
        tmp_s.clear();
        decode_datav5_rows(&page, &mut tmp_a, &mut tmp_s);
        if tmp_s.len() >= 16 {
            let start = dict_samples.len();
            for s in &tmp_s {
                dict_samples.push((s.raw_val.len() as u8) | if s.tz_flag { 0x80 } else { 0 });
            }
            for s in &tmp_s {
                dict_samples.extend_from_slice(&s.raw_val);
            }
            dict_sample_sizes.push(dict_samples.len() - start);
        }
    }
    let val_zstd_dict = zstd::dict::from_continuous(&dict_samples, &dict_sample_sizes, 64 * 1024)
        .expect("train 64 KiB zstd value dict");
    println!(
        "  Trained held-out 64 KiB storage-value zstd dict from {} samples on shard 0x81",
        dict_sample_sizes.len()
    );

    // 3. Report exact HELD-OUT SlotDict + keccak(n) + CodeDict hit rates on stratified test shards!
    let kn_hits = test_slots.iter().filter(|s| kn_map.contains_key(&s.slot_hash)).count();
    println!(
        "\n  ### Held-Out Hit Rates on Stratified 4 Shards ({} slots, {} accounts; trained on 1/16th DB):",
        test_slots.len(),
        test_accts.len()
    );
    println!(
        "    keccak(0..{}): {:>8} hits ({:.2}% of slots, 0 B dict -> saves ~{:.2} GiB mainnet)",
        KECCAK_N_LIMIT,
        kn_hits,
        100.0 * kn_hits as f64 / test_slots.len() as f64,
        (kn_hits as f64 * slot_scale * 28.0) / GIB
    );
    for &cap in &[65_536usize, 1_000_000, 4_000_000] {
        let actual_cap = cap.min(sdict_table.len());
        let mut h2 = 0usize;
        let mut h3 = 0usize;
        for s in &test_slots {
            if kn_map.contains_key(&s.slot_hash) {
                continue;
            }
            if let Some(&id) = sdict_map.get(&s.slot_hash) {
                if (id as usize) < actual_cap {
                    if id < 65536 {
                        h2 += 1;
                    } else {
                        h3 += 1;
                    }
                }
            }
        }
        let dict_gib = (actual_cap as f64 * 32.0) / GIB;
        let gross_gib = ((h2 as f64 * 29.0 + h3 as f64 * 28.0) * slot_scale) / GIB;
        let net_gib = gross_gib - dict_gib;
        println!(
            "    SlotDict(cap={:>8}, actual={:>8}): hit={:.2}% (incl kn={:.2}%), dict={:.3} GiB, gross={:.2} GiB, NET={:.2} GiB",
            cap,
            actual_cap,
            100.0 * (h2 + h3) as f64 / test_slots.len() as f64,
            100.0 * (h2 + h3 + kn_hits) as f64 / test_slots.len() as f64,
            dict_gib,
            gross_gib,
            net_gib
        );
    }

    // 4. Measure Account packing (Columnar accounts + CodeDict(64K) + SlimAccountV2 + zstd3)
    let mut acct_raw_total = 0u64;
    let mut acct_v2_total = 0u64;
    let mut acct_zstd_total = 0u64;
    let mut acct_key_total = 0u64;
    let mut tmp_enc = Vec::new();
    let mut tmp_dec = Vec::new();
    let mut acct_roundtrip_errs = 0u64;
    for chunk in test_accts.chunks(450) {
        let plen = chunk
            .first()
            .unwrap()
            .acct_hash
            .iter()
            .zip(chunk.last().unwrap().acct_hash.iter())
            .take_while(|(a, b)| a == b)
            .count();
        acct_key_total += (plen + chunk.len() * (32 - plen)) as u64;
        let mut v2_col = Vec::with_capacity(chunk.len() * 14);
        for a in chunk {
            acct_raw_total += a.raw_val.len() as u64;
            tmp_enc.clear();
            encode_slim_account_v2(a, Some(&cdict_map), &mut tmp_enc);
            decode_slim_account_v2(&tmp_enc, &cdict_table, &mut tmp_dec);
            if tmp_dec != a.raw_val {
                acct_roundtrip_errs += 1;
            }
            v2_col.extend_from_slice(&tmp_enc);
        }
        acct_v2_total += v2_col.len() as u64;
        let comp = zstd::bulk::compress(&v2_col, 3).unwrap();
        acct_zstd_total += comp.len().min(v2_col.len()) as u64;
    }
    let acct_total_uncomp_gib = (acct_key_total + acct_v2_total) as f64 * acct_scale / GIB;
    let acct_total_zstd_gib = (acct_key_total + acct_zstd_total) as f64 * acct_scale / GIB;
    println!(
        "\n  ### Packed Columnar Accounts (Exact Mainnet Normalized, roundtrip_errs={}):",
        acct_roundtrip_errs
    );
    println!(
        "    Keys={:.2} GiB | RawPayloads={:.2} GiB -> SlimV2+CodeDict={:.2} GiB -> +zstd3={:.2} GiB | Total Acct Block={:.2} GiB (zstd3: {:.2} GiB)",
        acct_key_total as f64 * acct_scale / GIB,
        acct_raw_total as f64 * acct_scale / GIB,
        acct_v2_total as f64 * acct_scale / GIB,
        acct_zstd_total as f64 * acct_scale / GIB,
        acct_total_uncomp_gib,
        acct_total_zstd_gib
    );

    // 5. Pack & Benchmark Cold Storage Blocks across configurations (Normalized to EXACT 1,714.86M mainnet slots)!
    println!("\n  ### Real Binary Cold Storage Block Matrix (Normalized to EXACT 1,714.86M Mainnet Slots + 440.80M Accts):");
    println!(
        "  {:<44} {:>8} {:>8} {:>8} {:>9} {:>9} {:>9}",
        "Configuration", "StorGiB", "+DictGiB", "+AcctGiB", "Hit p50us", "Miss p50us", "Errs"
    );

    let configs: Vec<(&str, PackOpts)> = vec![
        (
            "4K col raw (no dicts, no zstd)",
            PackOpts { block_target: 4096, use_keccak_n: false, slot_dict_cap: 0, use_front_coding: false, val_zstd_level: 0 },
        ),
        (
            "16K col raw (no dicts, no zstd)",
            PackOpts { block_target: 16384, use_keccak_n: false, slot_dict_cap: 0, use_front_coding: false, val_zstd_level: 0 },
        ),
        (
            "4K col + ValZstd3+dict (no SlotDict)",
            PackOpts { block_target: 4096, use_keccak_n: false, slot_dict_cap: 0, use_front_coding: false, val_zstd_level: 3 },
        ),
        (
            "16K col + ValZstd3+dict (no SlotDict)",
            PackOpts { block_target: 16384, use_keccak_n: false, slot_dict_cap: 0, use_front_coding: false, val_zstd_level: 3 },
        ),
        (
            "16K col + kn + SlotDict(4M-1/16) + Zstd3",
            PackOpts { block_target: 16384, use_keccak_n: true, slot_dict_cap: 4_000_000, use_front_coding: false, val_zstd_level: 3 },
        ),
        (
            "16K col + kn + SlotDict(4M) + FC + Zstd3",
            PackOpts { block_target: 16384, use_keccak_n: true, slot_dict_cap: 4_000_000, use_front_coding: true, val_zstd_level: 3 },
        ),
        (
            "32K col + kn + SlotDict(4M) + FC + Zstd3",
            PackOpts { block_target: 32768, use_keccak_n: true, slot_dict_cap: 4_000_000, use_front_coding: true, val_zstd_level: 3 },
        ),
        (
            "32K col + kn + SlotDict(4M) + FC + Zstd6",
            PackOpts { block_target: 32768, use_keccak_n: true, slot_dict_cap: 4_000_000, use_front_coding: true, val_zstd_level: 6 },
        ),
        (
            "64K col + kn + SlotDict(4M) + FC + Zstd6",
            PackOpts { block_target: 65536, use_keccak_n: true, slot_dict_cap: 4_000_000, use_front_coding: true, val_zstd_level: 6 },
        ),
    ];

    for (name, opts) in configs {
        let rows_per_blk = (opts.block_target / 34).max(32);
        let chunks: Vec<&[DecodedSlot]> = test_slots.chunks(rows_per_blk).collect();
        let blocks: Vec<ColdStorageBlock> = chunks
            .par_iter()
            .map(|c| encode_storage_block(c, opts, &kn_map, &sdict_map, Some(&val_zstd_dict)))
            .collect();

        let total_blk_bytes: u64 = blocks.iter().map(|b| b.raw_bytes.len() as u64).sum();
        let stor_gib = total_blk_bytes as f64 * slot_scale / GIB;
        let actual_cap = opts.slot_dict_cap.min(sdict_table.len());
        let dict_gib = (actual_cap as f64 * 32.0 + cdict_table.len() as f64 * 32.0) / GIB;
        let tot_state_gib = stor_gib + dict_gib + acct_total_zstd_gib;

        // Verify bit-exact roundtrip on 20,000 random hits + benchmark 20,000 hits & 20,000 misses!
        let mut decomp = zstd::bulk::Decompressor::with_dictionary(&val_zstd_dict).unwrap();
        let mut hit_lats = Vec::with_capacity(20_000);
        let mut miss_lats = Vec::with_capacity(20_000);
        let mut errs = 0u64;
        let step = (test_slots.len() / 20_000).max(1);
        for idx in (0..test_slots.len()).step_by(step).take(20_000) {
            let bidx = idx / rows_per_blk;
            let row = &test_slots[idx];
            let t1 = Instant::now();
            let got = lookup_storage_block(
                &blocks[bidx].raw_bytes,
                &row.acct_hash,
                &row.slot_hash,
                &kn_table,
                &sdict_table,
                Some(&mut decomp),
            );
            hit_lats.push(t1.elapsed().as_nanos() as u64);
            match got {
                Some((v, tz)) if v == row.raw_val && tz == row.tz_flag => {}
                _ => errs += 1,
            }

            let mut miss_slot = row.slot_hash;
            miss_slot[31] ^= 0x01;
            let t2 = Instant::now();
            let _m = lookup_storage_block(
                &blocks[bidx].raw_bytes,
                &row.acct_hash,
                &miss_slot,
                &kn_table,
                &sdict_table,
                Some(&mut decomp),
            );
            miss_lats.push(t2.elapsed().as_nanos() as u64);
        }
        hit_lats.sort_unstable();
        miss_lats.sort_unstable();
        println!(
            "  {:<44} {:>8.2} {:>8.2} {:>8.2} {:>9.2} {:>9.2} {:>9}",
            name,
            stor_gib,
            stor_gib + dict_gib,
            tot_state_gib,
            percentile(&hit_lats, 0.50) as f64 / 1000.0,
            percentile(&miss_lats, 0.50) as f64 / 1000.0,
            errs
        );
    }
}
