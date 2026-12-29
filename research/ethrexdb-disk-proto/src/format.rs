//! Read-only EthrexDB Format v6 page, code slab, and chain_history parsers + helpers.

use std::fs::File;
use std::os::unix::fs::FileExt;
use tiny_keccak::{Hasher, Keccak};

pub const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
pub const MIB: f64 = 1024.0 * 1024.0;

#[inline]
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Keccak::v256();
    let mut out = [0u8; 32];
    hasher.update(data);
    hasher.finalize(&mut out);
    out
}

#[inline]
pub fn u16le(b: &[u8], i: usize) -> usize {
    u16::from_le_bytes([b[i], b[i + 1]]) as usize
}

#[inline]
pub fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

#[inline]
pub fn u64le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        b[i],
        b[i + 1],
        b[i + 2],
        b[i + 3],
        b[i + 4],
        b[i + 5],
        b[i + 6],
        b[i + 7],
    ])
}

#[inline]
pub fn varint_len(v: &[u8]) -> usize {
    v.iter().position(|b| b & 0x80 == 0).unwrap_or(0) + 1
}

/// Decodes a `DataV5` page (row-oriented or columnar) into full 32-byte AccountHash / SlotHash rows.
#[derive(Clone, Debug)]
pub struct DecodedAccount {
    pub acct_hash: [u8; 32],
    pub raw_val: Vec<u8>, // exact SlimAccount payload (excluding storage_gen varint if any)
    pub flags: u8,
    pub nonce_len: u8,
    pub bal_len: u8,
    pub has_storage: bool,
    pub has_code: bool,
    pub storage_root: Option<[u8; 32]>,
    pub code_hash: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
pub struct DecodedSlot {
    pub acct_hash: [u8; 32],
    pub slot_hash: [u8; 32],
    /// Exact trimmed big-endian value bytes (with trailing-zero flag decoded back to canonical BE trimmed,
    /// OR stored raw_val + tz_flag so roundtrip is 100% lossless!).
    pub raw_val: Vec<u8>,
    pub tz_flag: bool,
}

/// Combine prefix nibbles (length `pn`) and suffix nibbles packed big-endian in `suffix_bytes`
/// into exact `out_bytes` (`total_nibbles / 2` bytes, must be even: 64 for account, 128 for slot).
#[inline]
pub fn combine_prefix_suffix(
    prefix_bytes: &[u8],
    pn: usize,
    suffix_bytes: &[u8],
    total_nibbles: usize,
    out: &mut [u8],
) {
    out.fill(0);
    // Copy prefix nibbles
    let full_prefix_bytes = pn / 2;
    out[..full_prefix_bytes].copy_from_slice(&prefix_bytes[..full_prefix_bytes]);
    if pn % 2 == 0 {
        let rem = total_nibbles / 2 - full_prefix_bytes;
        out[full_prefix_bytes..full_prefix_bytes + rem].copy_from_slice(&suffix_bytes[..rem]);
    } else {
        // Odd prefix nibble: high nibble of prefix_bytes[pn/2] is last prefix nibble.
        // Suffix nibbles are packed starting at high nibble of suffix_bytes[0].
        let mut prev = prefix_bytes[full_prefix_bytes] & 0xF0;
        let rem_nibbles = total_nibbles - pn;
        for j in 0..rem_nibbles {
            let s_nib = if j % 2 == 0 {
                suffix_bytes[j / 2] >> 4
            } else {
                suffix_bytes[j / 2] & 0x0F
            };
            let pos = pn + j;
            if pos % 2 == 1 {
                out[pos / 2] = prev | s_nib;
            } else {
                prev = s_nib << 4;
            }
        }
    }
}

/// Parse all accounts and storage slots from a single 4 KiB `DataV5` leaf page.
/// Ignores anchors (tags 4, 5). Returns `false` if not a `DataV5` page.
pub fn decode_datav5_rows(
    g: &[u8; 4096],
    accounts: &mut Vec<DecodedAccount>,
    slots: &mut Vec<DecodedSlot>,
) -> bool {
    if &g[..4] != b"EDP1" || g[4] != 6 {
        return false;
    }
    let pn = g[7] as usize;
    let cnt = u16le(g, 12);
    let _lo = u16le(g, 14);
    let hi = u16le(g, 16);
    let pb = pn.div_ceil(2);
    let pe = 64 + pb;
    let oc = g[pe] as usize;
    let prefix_slice = &g[64..pe];

    if oc == 255 {
        // Columnar single-owner storage leaf.
        // Prefix is always >= 64 nibbles (full 32B acct_hash + optional slot prefix bytes).
        let col_flags = g[pe + 1];
        let val_stride = (col_flags & 0x3f) as usize;
        let mut q = pe + 2;
        if col_flags & 0x40 != 0 {
            q += varint_len(&g[q..]);
        }
        let key_stride = 64 - pb; // bytes of slot suffix (pb >= 32, pn even for columnar)
        let keys_start = q;
        let keys_end = keys_start + cnt * key_stride;
        let mut acct_hash = [0u8; 32];
        acct_hash.copy_from_slice(&prefix_slice[..32]);
        let slot_prefix_bytes = pb - 32;

        if val_stride > 0 {
            // Mode 0: fixed value stride
            for i in 0..cnt {
                let mut slot_hash = [0u8; 32];
                if slot_prefix_bytes > 0 {
                    slot_hash[..slot_prefix_bytes].copy_from_slice(&prefix_slice[32..pb]);
                }
                let kslice = &g[keys_start + i * key_stride..keys_start + (i + 1) * key_stride];
                slot_hash[slot_prefix_bytes..32].copy_from_slice(kslice);
                let vstart = hi + i * val_stride;
                let vslice = &g[vstart..vstart + val_stride];
                slots.push(DecodedSlot {
                    acct_hash,
                    slot_hash,
                    raw_val: vslice.to_vec(),
                    tz_flag: false,
                });
            }
        } else {
            // Mode 1: variable value length
            let val_meta = &g[keys_end..keys_end + cnt];
            let mut voff = hi;
            for i in 0..cnt {
                let mut slot_hash = [0u8; 32];
                if slot_prefix_bytes > 0 {
                    slot_hash[..slot_prefix_bytes].copy_from_slice(&prefix_slice[32..pb]);
                }
                let kslice = &g[keys_start + i * key_stride..keys_start + (i + 1) * key_stride];
                slot_hash[slot_prefix_bytes..32].copy_from_slice(kslice);
                let m = val_meta[i];
                let tz_flag = (m & 0x80) != 0;
                let vlen = (m & 0x3f) as usize + usize::from(tz_flag);
                let vslice = &g[voff..voff + vlen];
                voff += vlen;
                slots.push(DecodedSlot {
                    acct_hash,
                    slot_hash,
                    raw_val: vslice.to_vec(),
                    tz_flag,
                });
            }
        }
        return true;
    }

    // Standard row-oriented DataV5 leaf
    let ob = if pn <= 60 { (64 - pn).div_ceil(2) } else { 0 };
    let owner_base = pe + 1;
    let ds = owner_base + oc * ob;
    let mut prev = 4096usize;

    for i in 0..cnt {
        let s = ds + 4 * i;
        let off = u16le(g, s);
        let aux = g[s + 2] as usize;
        let f = g[s + 3];
        let tag = f & 7;
        let dict = (f & 8) != 0;
        let kl = match tag {
            1 => {
                if dict {
                    0
                } else {
                    (64 - pn).div_ceil(2)
                }
            }
            3 => {
                if dict {
                    32
                } else {
                    (128 - pn).div_ceil(2)
                }
            }
            _ => aux.div_ceil(2),
        };
        let kbytes = &g[off..off + kl];
        let v = &g[off + kl..prev];
        prev = off;

        match tag {
            1 => {
                let mut acct_hash = [0u8; 32];
                if dict {
                    let owner_idx = aux;
                    let oslice = &g[owner_base + owner_idx * ob..owner_base + (owner_idx + 1) * ob];
                    combine_prefix_suffix(prefix_slice, pn, oslice, 64, &mut acct_hash);
                } else {
                    combine_prefix_suffix(prefix_slice, pn, kbytes, 64, &mut acct_hash);
                }
                let gen_skip = if (f & 0x20) != 0 { varint_len(v) } else { 0 };
                let payload = &v[gen_skip..];
                let flags = payload[0];
                let nonce_len = payload[1];
                let bal_len = payload[2];
                let has_storage = (flags & 1) != 0;
                let has_code = (flags & 2) != 0;
                let mut pos = 3 + nonce_len as usize + bal_len as usize;
                let storage_root = if has_storage {
                    let mut sr = [0u8; 32];
                    sr.copy_from_slice(&payload[pos..pos + 32]);
                    pos += 32;
                    Some(sr)
                } else {
                    None
                };
                let code_hash = if has_code {
                    let mut ch = [0u8; 32];
                    ch.copy_from_slice(&payload[pos..pos + 32]);
                    Some(ch)
                } else {
                    None
                };
                accounts.push(DecodedAccount {
                    acct_hash,
                    raw_val: payload.to_vec(),
                    flags,
                    nonce_len,
                    bal_len,
                    has_storage,
                    has_code,
                    storage_root,
                    code_hash,
                });
            }
            3 => {
                let mut acct_hash = [0u8; 32];
                let mut slot_hash = [0u8; 32];
                if dict {
                    let owner_idx = aux;
                    let oslice = &g[owner_base + owner_idx * ob..owner_base + (owner_idx + 1) * ob];
                    combine_prefix_suffix(prefix_slice, pn, oslice, 64, &mut acct_hash);
                    slot_hash.copy_from_slice(kbytes);
                } else {
                    let mut full = [0u8; 64];
                    combine_prefix_suffix(prefix_slice, pn, kbytes, 128, &mut full);
                    acct_hash.copy_from_slice(&full[..32]);
                    slot_hash.copy_from_slice(&full[32..64]);
                }
                let tz_flag = (f & 0x40) != 0;
                slots.push(DecodedSlot {
                    acct_hash,
                    slot_hash,
                    raw_val: v.to_vec(),
                    tz_flag,
                });
            }
            _ => {}
        }
    }
    true
}

/// Reads the 256-entry FanOut root (page 2 or referenced by latest RootPage) to find exact page range
/// or scan pages of a specific shard via B+ tree traversal.
/// Even faster: walk `physical_root` FanOut -> BranchV3 -> Leaf for a single byte-shard `0x00..=0xFF`!
pub fn collect_shard_leaves(file: &File, shard: u8) -> Vec<u64> {
    let mut root0 = [0u8; 4096];
    let mut root1 = [0u8; 4096];
    file.read_exact_at(&mut root0, 0).unwrap();
    file.read_exact_at(&mut root1, 4096).unwrap();

    let gen0 = u64le(&root0, 24);
    let gen1 = u64le(&root1, 24);
    let root = if gen1 > gen0 && &root1[..8] == b"ETHRXDB\0" {
        &root1
    } else {
        &root0
    };
    // RootPage v4+: physical_root PageRef is at offset 152..168 (id at 152..160, gen at 160..168)
    let phys_root_id = u64le(root, 152);

    let mut page = [0u8; 4096];
    file.read_exact_at(&mut page, phys_root_id * 4096).unwrap();
    let mut leaves = Vec::new();
    let mut stack = Vec::new();

    if page[4] == 4 {
        // FanOutPage: 256 × 12-byte PageRef48 starting at offset 64
        let ref_off = 64 + (shard as usize) * 12;
        let child_id = u64le_48(&page[ref_off..ref_off + 6]);
        if child_id != 0 {
            stack.push(child_id);
        }
    } else {
        stack.push(phys_root_id);
    }

    while let Some(pid) = stack.pop() {
        file.read_exact_at(&mut page, pid * 4096).unwrap();
        let kind = page[4];
        match kind {
            6 | 1 => {
                leaves.push(pid);
            }
            5 => {
                // BranchV3: slots of 4 bytes [off: u16, klen: u8, flags: u8], each cell has key + 12B PageRef48
                let pn = page[7] as usize;
                let cnt = u16le(&page, 12);
                let pb = pn.div_ceil(2);
                let ds = 64 + pb;
                // Push in reverse so pop() visits in sorted order!
                let mut prev = 4096usize;
                let mut children = Vec::with_capacity(cnt);
                for i in 0..cnt {
                    let s = ds + 4 * i;
                    let off = u16le(&page, s);
                    let cell = &page[off..prev];
                    prev = off;
                    // Last 12 bytes of cell are PageRef48 (6B id + 6B birth_gen)
                    let cid = u64le_48(&cell[cell.len() - 12..cell.len() - 6]);
                    children.push(cid);
                }
                for cid in children.into_iter().rev() {
                    stack.push(cid);
                }
            }
            2 => {
                // Legacy Branch
                let pn = page[7] as usize;
                let cnt = u16le(&page, 12);
                let pb = pn.div_ceil(2);
                let ds = 64 + pb;
                let mut prev = 4096usize;
                let mut children = Vec::with_capacity(cnt);
                for i in 0..cnt {
                    let s = ds + 6 * i;
                    let off = u16le(&page, s);
                    let cell = &page[off..prev];
                    prev = off;
                    let cid = u64le(&cell[cell.len() - 16..cell.len() - 8], 0);
                    children.push(cid);
                }
                for cid in children.into_iter().rev() {
                    stack.push(cid);
                }
            }
            _ => {}
        }
    }
    leaves
}

#[inline]
pub fn u64le_48(b: &[u8]) -> u64 {
    (b[0] as u64)
        | ((b[1] as u64) << 8)
        | ((b[2] as u64) << 16)
        | ((b[3] as u64) << 24)
        | ((b[4] as u64) << 32)
        | ((b[5] as u64) << 40)
}

pub fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
