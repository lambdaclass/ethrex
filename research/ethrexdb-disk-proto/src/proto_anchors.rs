//! Prototype 1 (`proto-anchors`): Real MPT Keccak-256 recompute benchmark on real mainnet buckets
//! of sizes 16..512, quantifying the exact disk-vs-CPU tradeoff of dropping leaf/low-level anchors.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;

use crate::format::{
    DecodedAccount, DecodedSlot, collect_shard_leaves, decode_datav5_rows, keccak256, percentile,
};

/// Minimal exact Ethereum MPT hash of a sorted slice of `(key_nibbles, rlp_value)` pairs.
/// Computes real RLP-encoded Leaf, Extension, and Branch nodes with real `keccak256`.
fn mpt_hash_slice(entries: &[([u8; 64], Vec<u8>)], depth: usize) -> Vec<u8> {
    if entries.is_empty() {
        return Vec::new();
    }
    if entries.len() == 1 {
        let (k, v) = &entries[0];
        let mut enc = encode_leaf_or_ext(&k[depth..], true, v);
        if enc.len() >= 32 {
            let h = keccak256(&enc);
            enc.clear();
            enc.push(0xa0);
            enc.extend_from_slice(&h);
        }
        return enc;
    }
    // Find longest common nibble prefix from `depth`
    let first = &entries[0].0;
    let last = &entries[entries.len() - 1].0;
    let mut common = depth;
    while common < 64 && first[common] == last[common] {
        common += 1;
    }
    // Build 16-way branch at `common`
    let mut branch_items: Vec<Vec<u8>> = Vec::with_capacity(17);
    let mut idx = 0usize;
    for nib in 0u8..16 {
        let start = idx;
        while idx < entries.len() && entries[idx].0[common] == nib {
            idx += 1;
        }
        if start == idx {
            branch_items.push(vec![0x80]); // empty RLP string
        } else {
            let child = mpt_hash_slice(&entries[start..idx], common + 1);
            branch_items.push(child);
        }
    }
    branch_items.push(vec![0x80]); // branch value empty

    let body_len: usize = branch_items.iter().map(Vec::len).sum();
    let mut branch = Vec::with_capacity(body_len + 4);
    push_rlp_list_header(&mut branch, body_len);
    for it in branch_items {
        branch.extend_from_slice(&it);
    }
    let branch_ref = if branch.len() >= 32 {
        let h = keccak256(&branch);
        let mut r = Vec::with_capacity(33);
        r.push(0xa0);
        r.extend_from_slice(&h);
        r
    } else {
        branch
    };

    if common > depth {
        let mut ext = encode_leaf_or_ext(&first[depth..common], false, &branch_ref);
        if ext.len() >= 32 {
            let h = keccak256(&ext);
            ext.clear();
            ext.push(0xa0);
            ext.extend_from_slice(&h);
        }
        ext
    } else {
        branch_ref
    }
}

fn push_rlp_bytes(out: &mut Vec<u8>, b: &[u8]) {
    if b.len() == 1 && b[0] < 0x80 {
        out.push(b[0]);
    } else if b.len() < 56 {
        out.push(0x80 + b.len() as u8);
        out.extend_from_slice(b);
    } else {
        let len_bytes = b.len().to_be_bytes();
        let first_nz = len_bytes.iter().position(|&x| x != 0).unwrap_or(7);
        let l = 8 - first_nz;
        out.push(0xb7 + l as u8);
        out.extend_from_slice(&len_bytes[first_nz..]);
        out.extend_from_slice(b);
    }
}

fn push_rlp_list_header(out: &mut Vec<u8>, payload_len: usize) {
    if payload_len < 56 {
        out.push(0xc0 + payload_len as u8);
    } else {
        let len_bytes = payload_len.to_be_bytes();
        let first_nz = len_bytes.iter().position(|&x| x != 0).unwrap_or(7);
        let l = 8 - first_nz;
        out.push(0xf7 + l as u8);
        out.extend_from_slice(&len_bytes[first_nz..]);
    }
}

fn encode_leaf_or_ext(nibs: &[u8], is_leaf: bool, val_or_child: &[u8]) -> Vec<u8> {
    let odd = nibs.len() % 2 == 1;
    let flag: u8 = (if is_leaf { 2 } else { 0 }) + (if odd { 1 } else { 0 });
    let mut hp = Vec::with_capacity(nibs.len() / 2 + 1);
    if odd {
        hp.push((flag << 4) | nibs[0]);
        for c in nibs[1..].chunks_exact(2) {
            hp.push((c[0] << 4) | c[1]);
        }
    } else {
        hp.push(flag << 4);
        for c in nibs.chunks_exact(2) {
            hp.push((c[0] << 4) | c[1]);
        }
    }
    let mut hp_rlp = Vec::with_capacity(hp.len() + 2);
    push_rlp_bytes(&mut hp_rlp, &hp);
    let mut val_rlp = Vec::with_capacity(val_or_child.len() + 4);
    if is_leaf {
        push_rlp_bytes(&mut val_rlp, val_or_child);
    } else {
        val_rlp.extend_from_slice(val_or_child);
    }
    let mut out = Vec::with_capacity(hp_rlp.len() + val_rlp.len() + 4);
    push_rlp_list_header(&mut out, hp_rlp.len() + val_rlp.len());
    out.extend_from_slice(&hp_rlp);
    out.extend_from_slice(&val_rlp);
    out
}

fn to_nibbles(h: &[u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for i in 0..32 {
        out[2 * i] = h[i] >> 4;
        out[2 * i + 1] = h[i] & 0x0f;
    }
    out
}

pub fn run_proto_anchors(datadir: &Path) {
    println!("\n==========================================================================");
    println!("PROTOTYPE 1: ANCHOR-FREE LEAF / THRESHOLD SWEEP + REAL MPT KECCAK BENCH");
    println!("==========================================================================");

    let state_path = datadir.join("ethrexdb.dat");
    let f = File::open(&state_path).expect("open ethrexdb.dat");

    // Load shard 0x80 leaves in sorted order to get real contiguous account & storage buckets
    let leaves = collect_shard_leaves(&f, 0x80);
    println!("  Loaded shard 0x80 tree: {} leaves", leaves.len());

    let mut accts: Vec<DecodedAccount> = Vec::new();
    let mut slots: Vec<DecodedSlot> = Vec::new();
    let mut page = [0u8; 4096];
    // Read first 40,000 leaves of shard 0x80 (~160 MiB) for real bucket benchmarks
    for &pid in leaves.iter().take(40_000) {
        f.read_exact_at(&mut page, pid * 4096).unwrap();
        decode_datav5_rows(&page, &mut accts, &mut slots);
    }
    println!("  Decoded {} real accounts, {} real storage slots", accts.len(), slots.len());

    // Convert into MPT entries (already sorted by hash within each bucket)
    let acct_entries: Vec<([u8; 64], Vec<u8>)> = accts
        .iter()
        .take(200_000)
        .map(|a| (to_nibbles(&a.acct_hash), a.raw_val.clone()))
        .collect();
    let slot_entries: Vec<([u8; 64], Vec<u8>)> = slots
        .iter()
        .take(400_000)
        .map(|s| (to_nibbles(&s.slot_hash), s.raw_val.clone()))
        .collect();

    println!("\n  Real Single-Thread Scalar tiny-keccak MPT Bucket Rehash Latency (Note: AVX-512 8-lane SIMD is ~3.5-5x faster):");
    println!(
        "  {:<12} {:>8} {:>10} {:>10} {:>10} {:>14} {:>14}",
        "Kind", "BucketN", "p50 us", "p95 us", "p99 us", "8-core blk ms", "AVX512 est ms"
    );

    // A typical mainnet block dirties ~250 account buckets and ~400 storage buckets
    for (kind, data, dirty_per_blk) in [
        ("Account", &acct_entries, 250usize),
        ("Storage", &slot_entries, 400usize),
    ] {
        for &bsize in &[16usize, 32, 64, 128, 256, 512] {
            let n_buckets = 500.min(data.len() / bsize);
            let mut lats = Vec::with_capacity(n_buckets);
            let mut sink = 0u8;
            for b in 0..n_buckets {
                let mut slice = data[b * bsize..(b + 1) * bsize].to_vec();
                slice.sort_by(|a, b| a.0.cmp(&b.0));
                slice.dedup_by(|a, b| a.0 == b.0);
                let t0 = Instant::now();
                let root = mpt_hash_slice(&slice, 0);
                let ns = t0.elapsed().as_nanos() as u64;
                sink ^= root.first().copied().unwrap_or(0);
                lats.push(ns);
            }
            std::hint::black_box(sink);
            lats.sort_unstable();
            let p50 = percentile(&lats, 0.50) as f64 / 1000.0;
            let p95 = percentile(&lats, 0.95) as f64 / 1000.0;
            let p99 = percentile(&lats, 0.99) as f64 / 1000.0;
            let mean_us = (lats.iter().sum::<u64>() as f64 / lats.len() as f64) / 1000.0;

            // Also measure real 8-thread rayon parallel wall time for `dirty_per_blk` buckets!
            let buckets: Vec<Vec<([u8; 64], Vec<u8>)>> = (0..dirty_per_blk)
                .map(|b| {
                    let off = (b % n_buckets) * bsize;
                    let mut s = data[off..off + bsize].to_vec();
                    s.sort_by(|a, b| a.0.cmp(&b.0));
                    s.dedup_by(|a, b| a.0 == b.0);
                    s
                })
                .collect();
            let tp = Instant::now();
            let par_sink: u8 = buckets
                .par_iter()
                .map(|s| mpt_hash_slice(s, 0).first().copied().unwrap_or(0))
                .reduce(|| 0, |a, b| a ^ b);
            let par_ms = tp.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(par_sink);

            let avx_est_ms = (mean_us * dirty_per_blk as f64) / (8.0 * 4.0 * 1000.0);
            println!(
                "  {:<12} {:>8} {:>10.2} {:>10.2} {:>10.2} {:>14.3} {:>14.3}",
                kind, bsize, p50, p95, p99, par_ms, avx_est_ms
            );
        }
    }
}
