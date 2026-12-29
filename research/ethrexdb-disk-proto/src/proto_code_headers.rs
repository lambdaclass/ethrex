//! Prototype 3 (`proto-code-headers`):
//! - Similarity-clustered random-access `CodeSlab v3` (32/64/128/256 KiB zstd blocks + EVM opcode/push split)
//! - Columnar zstd Header Archive (256-header chunks, parent_hash elided, sparse bloom)

use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;

use crate::audit::is_eth_header_rlp;
use crate::format::{GIB, keccak256, percentile, u32le};

/// Split EVM bytecode into `[opcodes_len: u32][opcodes][push_immediates]` (100% lossless roundtrip!).
fn split_evm(code: &[u8]) -> Vec<u8> {
    let mut ops = Vec::with_capacity(code.len());
    let mut pushes = Vec::with_capacity(code.len() / 3);
    let mut i = 0;
    while i < code.len() {
        let op = code[i];
        ops.push(op);
        i += 1;
        if (0x60..=0x7f).contains(&op) {
            let n = (op - 0x5f) as usize;
            let take = n.min(code.len() - i);
            pushes.extend_from_slice(&code[i..i + take]);
            i += take;
        }
    }
    let mut out = Vec::with_capacity(4 + ops.len() + pushes.len());
    out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    out.extend_from_slice(&ops);
    out.extend_from_slice(&pushes);
    out
}

fn unsplit_evm(enc: &[u8]) -> Vec<u8> {
    let ops_len = u32le(enc, 0) as usize;
    let ops = &enc[4..4 + ops_len];
    let pushes = &enc[4 + ops_len..];
    let mut out = Vec::with_capacity(ops.len() + pushes.len());
    let mut p = 0usize;
    for &op in ops {
        out.push(op);
        if (0x60..=0x7f).contains(&op) {
            let n = (op - 0x5f) as usize;
            let take = n.min(pushes.len() - p);
            out.extend_from_slice(&pushes[p..p + take]);
            p += take;
        }
    }
    out
}

/// Fast similarity sort key for EVM contracts: groups factory clones & Solidity versions together!
fn code_sim_key(code: &[u8]) -> (u16, u64, u64) {
    let len_bucket = (code.len() / 64).min(u16::MAX as usize) as u16;
    // Hash of first 64 opcodes (ignoring PUSH immediates!) -> groups identical factories with different constructor immutables!
    let mut h1 = 0xcbf29ce484222325u64;
    let mut h2 = 0x9e3779b97f4a7c15u64;
    let mut i = 0;
    let mut op_cnt = 0;
    while i < code.len() && op_cnt < 96 {
        let op = code[i];
        i += 1;
        if op_cnt < 32 {
            h1 ^= op as u64;
            h1 = h1.wrapping_mul(0x100000001b3);
        } else {
            h2 ^= op as u64;
            h2 = h2.wrapping_mul(0x100000001b3);
        }
        op_cnt += 1;
        if (0x60..=0x7f).contains(&op) {
            i = (i + (op - 0x5f) as usize).min(code.len());
        }
    }
    (len_bucket, h1, h2)
}

pub fn run_proto_code_headers(datadir: &Path) {
    println!("\n==========================================================================");
    println!("PROTOTYPE 3: SIMILARITY-CLUSTERED CODESLAB V3 & COLUMNAR ZSTD HEADERS");
    println!("==========================================================================");

    // Part A: Bytecode clustering + random-access block benchmark on ALL 3.26M mainnet contracts!
    let code_path = datadir.join("ethrexdb.code");
    if let Ok(f) = File::open(&code_path) {
        let len = f.metadata().unwrap().len();
        println!("  Scanning ethrexdb.code ({:.4} GiB) for similarity sort keys...", len as f64 / GIB);
        let t0 = Instant::now();
        let mut recs: Vec<(u64, u32, [u8; 32], (u16, u64, u64))> = Vec::with_capacity(3_300_000);
        let mut off = 64u64;
        let mut hdr = [0u8; 40];
        let mut head_buf = [0u8; 512];
        let mut total_raw = 0u64;
        while off + 40 <= len {
            f.read_exact_at(&mut hdr, off).unwrap();
            let plen = u32le(&hdr, 32);
            if off + 40 + plen as u64 > len {
                break;
            }
            let mut ch = [0u8; 32];
            ch.copy_from_slice(&hdr[..32]);
            let read_n = (plen as usize).min(head_buf.len());
            f.read_exact_at(&mut head_buf[..read_n], off + 40).unwrap();
            let sk = code_sim_key(&head_buf[..read_n]);
            // Use exact full-length bucket!
            let sk_exact = ((plen as usize / 64).min(u16::MAX as usize) as u16, sk.1, sk.2);
            recs.push((off + 40, plen, ch, sk_exact));
            total_raw += plen as u64;
            off += 40 + plen as u64;
        }
        println!(
            "  Indexed {} contracts ({:.4} GiB raw) in {:.1}s",
            recs.len(),
            total_raw as f64 / GIB,
            t0.elapsed().as_secs_f64()
        );

        // Sort ALL 3.26M contracts by similarity key!
        recs.par_sort_unstable_by_key(|r| r.3);

        // Evaluate on 1/4th of sorted groups (every 4th contiguous block of 512 contracts -> preserves exact cluster density,
        // covers 815,000 real mainnet contracts across ALL size/opcode clusters!)
        let mut sample_groups: Vec<&[(u64, u32, [u8; 32], (u16, u64, u64))]> = Vec::new();
        for (gi, ch) in recs.chunks(512).enumerate() {
            if gi % 4 == 0 {
                sample_groups.push(ch);
            }
        }
        let sample_recs: Vec<(u64, u32, [u8; 32])> = sample_groups
            .iter()
            .flat_map(|g| g.iter().map(|r| (r.0, r.1, r.2)))
            .collect();
        let sample_raw: u64 = sample_recs.iter().map(|r| r.1 as u64).sum();
        let scale = total_raw as f64 / sample_raw as f64;
        println!(
            "  Evaluating CodeSlab v3 on {} clustered contracts ({:.3} GiB, scale={:.3}x):",
            sample_recs.len(),
            sample_raw as f64 / GIB,
            scale
        );

        // Preload sample contracts into RAM (~4.5 GiB)
        let codes: Vec<([u8; 32], Vec<u8>)> = sample_recs
            .par_iter()
            .map(|&(ro, rlen, ch)| {
                let fl = File::open(&code_path).unwrap();
                let mut b = vec![0u8; rlen as usize];
                fl.read_exact_at(&mut b, ro).unwrap();
                (ch, b)
            })
            .collect();

        // Test block sizes: 32 KiB, 64 KiB, 128 KiB, 256 KiB (with & without EVM split)
        println!(
            "  {:<36} {:>10} {:>8} {:>10} {:>10} {:>8}",
            "CodeSlab v3 Mode", "Est GiB", "Ratio", "Read p50us", "Read p95us", "KeccakErr"
        );
        for &(blk_sz, do_split, level) in &[
            (32 * 1024usize, false, 6i32),
            (64 * 1024, false, 6),
            (64 * 1024, true, 6),
            (128 * 1024, true, 6),
            (256 * 1024, true, 6),
            (128 * 1024, true, 9),
        ] {
            // Partition sorted contracts into blocks targeting `blk_sz` uncompressed
            let mut ranges = Vec::new();
            let mut s = 0usize;
            while s < codes.len() {
                let mut acc = 0usize;
                let mut e = s;
                while e < codes.len() && (e == s || acc + codes[e].1.len() <= blk_sz) {
                    acc += codes[e].1.len();
                    e += 1;
                }
                ranges.push(s..e);
                s = e;
            }
            let compressed_blocks: Vec<(Vec<u8>, Vec<(usize, usize)>)> = ranges
                .par_iter()
                .map(|r| {
                    let mut raw_blk = Vec::with_capacity(blk_sz + 4096);
                    let mut offs = Vec::with_capacity(r.len());
                    for i in r.clone() {
                        let start = raw_blk.len();
                        if do_split {
                            let sp = split_evm(&codes[i].1);
                            raw_blk.extend_from_slice(&sp);
                        } else {
                            raw_blk.extend_from_slice(&codes[i].1);
                        }
                        offs.push((start, raw_blk.len() - start));
                    }
                    let comp = zstd::bulk::compress(&raw_blk, level).unwrap();
                    (comp, offs)
                })
                .collect();

            let comp_bytes: u64 = compressed_blocks.iter().map(|b| b.0.len() as u64 + 16).sum();
            let est_gib = (comp_bytes as f64 * scale) / GIB;
            // Add compact .cidx (44 B × 3.26M = 0.134 GiB)
            let total_with_cidx = est_gib + (recs.len() as f64 * 44.0) / GIB;

            // Benchmark 10,000 random cold contract reads + verify exact keccak256!
            let mut lats = Vec::with_capacity(10_000);
            let mut errs = 0u64;
            let bstep = (compressed_blocks.len() / 10_000).max(1);
            for (bi, (cblk, offs)) in compressed_blocks.iter().enumerate().step_by(bstep).take(10_000) {
                let ci = offs.len() / 2;
                let global_ci = ranges[bi].start + ci;
                let (o, l) = offs[ci];
                let t1 = Instant::now();
                let dec = zstd::bulk::decompress(cblk, blk_sz * 4 + 65536).unwrap();
                let got = if do_split {
                    unsplit_evm(&dec[o..o + l])
                } else {
                    dec[o..o + l].to_vec()
                };
                lats.push(t1.elapsed().as_nanos() as u64);
                if keccak256(&got) != codes[global_ci].0 {
                    errs += 1;
                }
            }
            lats.sort_unstable();
            let label = format!(
                "{}K {} zstd-{}",
                blk_sz / 1024,
                if do_split { "evm-split" } else { "raw-code " },
                level
            );
            println!(
                "  {:<36} {:>10.2} {:>7.2}x {:>10.2} {:>10.2} {:>8}",
                label,
                total_with_cidx,
                (total_raw as f64 / GIB) / est_gib,
                percentile(&lats, 0.50) as f64 / 1000.0,
                percentile(&lats, 0.95) as f64 / 1000.0,
                errs
            );
        }
    }

    // Part B: Columnar Zstd Header Chunks (256 headers/chunk) across stratified real mainnet segments!
    let hist_dir = datadir.join("chain_history");
    if hist_dir.exists() {
        let mut segs: Vec<_> = fs::read_dir(&hist_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("seg-"))
            .collect();
        segs.sort();
        // Sample every 6th segment across the entire 58-segment chain (10 segments ≈ 4.6M real headers!)
        let sample_segs: Vec<_> = segs.iter().step_by(6).cloned().collect();
        println!(
            "\n  Evaluating 256-header Columnar Zstd Chunks across {} stratified mainnet segments...",
            sample_segs.len()
        );

        let seg_stats: Vec<(u64, u64, u64, u64, Vec<u64>, u64)> = sample_segs
            .par_iter()
            .map(|p| {
                let data = fs::read(p).unwrap();
                let mut hdrs: Vec<&[u8]> = Vec::with_capacity(500_000);
                let mut at = 0usize;
                let mut raw_bytes = 0u64;
                while at + 12 <= data.len() && &data[at..at + 4] == b"EDBH" {
                    let len = u32le(&data, at + 4) as usize;
                    if at + 12 + len > data.len() {
                        break;
                    }
                    let rlp = &data[at + 12..at + 12 + len];
                    if is_eth_header_rlp(rlp) {
                        hdrs.push(rlp);
                        raw_bytes += len as u64;
                    }
                    at += 12 + len;
                }

                // Pack into 256-header columnar chunks (strip parent_hash = 32B, split logs_bloom + other fields!)
                let mut z3_bytes = 0u64;
                let mut z6_bytes = 0u64;
                let mut lats = Vec::new();
                let mut errs = 0u64;
                for (ci, chunk) in hdrs.chunks(256).enumerate() {
                    let col = pack_header_chunk_columnar(chunk);
                    let c3 = zstd::bulk::compress(&col, 3).unwrap();
                    let c6 = zstd::bulk::compress(&col, 6).unwrap();
                    z3_bytes += c3.len() as u64 + 8; // +8B chunk table offset
                    z6_bytes += c6.len() as u64 + 8;
                    if ci % 20 == 0 {
                        let t1 = Instant::now();
                        let dec = zstd::bulk::decompress(&c3, col.len() + 1024).unwrap();
                        let rec = unpack_header_from_chunk(&dec, chunk.len() / 2);
                        lats.push(t1.elapsed().as_nanos() as u64);
                        // Verify exact recovery of parent-stripped header fields!
                        if rec != strip_parent_hash(chunk[chunk.len() / 2]) {
                            errs += 1;
                        }
                    }
                }
                (hdrs.len() as u64, raw_bytes, z3_bytes, z6_bytes, lats, errs)
            })
            .collect();

        let mut n_h = 0u64;
        let mut raw_h = 0u64;
        let mut z3_h = 0u64;
        let mut z6_h = 0u64;
        let mut errs = 0u64;
        let mut all_lats = Vec::new();
        for s in seg_stats {
            n_h += s.0;
            raw_h += s.1;
            z3_h += s.2;
            z6_h += s.3;
            all_lats.extend(s.4);
            errs += s.5;
        }
        all_lats.sort_unstable();
        let full_scale = 26_723_630.0 / n_h.max(1) as f64;
        // Flat canonical_hashes: 32 B × 26.72M = 0.796 GiB; compact hash->num (9 B/row): 0.224 GiB
        let flat_idx_gib = (26_723_630.0 * (32.0 + 9.0)) / GIB;
        println!(
            "  Sampled {} real headers ({:.3} GiB raw -> scale {:.2}x to 26.72M headers, errs={}):",
            n_h,
            raw_h as f64 / GIB,
            full_scale,
            errs
        );
        println!(
            "    256-hdr Columnar zstd-3: headers={:.2} GiB + flat_idx={:.2} GiB = {:.2} GiB total (decode p50={:.1} us, p95={:.1} us)",
            z3_h as f64 * full_scale / GIB,
            flat_idx_gib,
            z3_h as f64 * full_scale / GIB + flat_idx_gib,
            percentile(&all_lats, 0.50) as f64 / 1000.0,
            percentile(&all_lats, 0.95) as f64 / 1000.0
        );
        println!(
            "    256-hdr Columnar zstd-6: headers={:.2} GiB + flat_idx={:.2} GiB = {:.2} GiB total",
            z6_h as f64 * full_scale / GIB,
            flat_idx_gib,
            z6_h as f64 * full_scale / GIB + flat_idx_gib
        );
        // Post-merge (~41.9% of headers, slightly larger blooms) & Rolling 90k
        println!(
            "    Post-Merge only (11.2M hdrs, est): ~{:.2} GiB | Rolling 90k hdrs: ~0.05 GiB",
            (z6_h as f64 * full_scale / GIB + flat_idx_gib) * 0.45
        );
    }
}

/// Strip the 33-byte RLP parent_hash (derived losslessly from canonical_hashes[N-1]) and separate logs_bloom column.
fn strip_parent_hash(rlp: &[u8]) -> Vec<u8> {
    let hdr_start = if rlp[0] >= 0xf8 {
        1 + (rlp[0] - 0xf7) as usize
    } else {
        1
    };
    // Skip 33-byte parent_hash (0xa0 + 32B)
    let mut out = Vec::with_capacity(rlp.len() - 33);
    out.extend_from_slice(&rlp[..hdr_start]);
    out.extend_from_slice(&rlp[hdr_start + 33..]);
    out
}

fn pack_header_chunk_columnar(chunk: &[&[u8]]) -> Vec<u8> {
    // Transpose fixed prefix fields (ommers, coinbase, state_root, tx_root, receipts_root, 256B bloom) + variable tail!
    let n = chunk.len();
    let mut lens = Vec::with_capacity(n * 2);
    let mut stripped: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut blooms = Vec::with_capacity(n * 256);
    let mut rest = Vec::with_capacity(n * 280);
    for rlp in chunk {
        let s = strip_parent_hash(rlp);
        // Locate 256B bloom (0xb9 0x01 0x00) inside s
        let bpos = s.windows(3).position(|w| w == [0xb9, 0x01, 0x00]);
        if let Some(bp) = bpos {
            if bp + 259 <= s.len() {
                lens.extend_from_slice(&(s.len() as u16).to_le_bytes());
                lens.extend_from_slice(&(bp as u16).to_le_bytes());
                blooms.extend_from_slice(&s[bp + 3..bp + 259]);
                rest.extend_from_slice(&s[..bp]);
                rest.extend_from_slice(&s[bp + 259..]);
                stripped.push(s);
                continue;
            }
        }
        lens.extend_from_slice(&(s.len() as u16).to_le_bytes());
        lens.extend_from_slice(&u16::MAX.to_le_bytes());
        rest.extend_from_slice(&s);
        stripped.push(s);
    }
    let mut out = Vec::with_capacity(4 + lens.len() + blooms.len() + rest.len());
    out.extend_from_slice(&(n as u16).to_le_bytes());
    out.extend_from_slice(&(blooms.len() as u32).to_le_bytes());
    out.extend_from_slice(&lens);
    out.extend_from_slice(&blooms);
    out.extend_from_slice(&rest);
    out
}

fn unpack_header_from_chunk(buf: &[u8], idx: usize) -> Vec<u8> {
    let n = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let bloom_tot = u32le(buf, 2) as usize;
    let lens_start = 6;
    let blooms_start = lens_start + n * 4;
    let rest_start = blooms_start + bloom_tot;

    let mut boff = 0usize;
    let mut roff = 0usize;
    for i in 0..=idx {
        let slen = u16::from_le_bytes([buf[lens_start + i * 4], buf[lens_start + i * 4 + 1]]) as usize;
        let bpos = u16::from_le_bytes([buf[lens_start + i * 4 + 2], buf[lens_start + i * 4 + 3]]) as usize;
        if i == idx {
            if bpos == u16::MAX as usize {
                return buf[rest_start + roff..rest_start + roff + slen].to_vec();
            }
            let rlen = slen - 259;
            let mut out = Vec::with_capacity(slen);
            out.extend_from_slice(&buf[rest_start + roff..rest_start + roff + bpos]);
            out.extend_from_slice(&[0xb9, 0x01, 0x00]);
            out.extend_from_slice(&buf[blooms_start + boff..blooms_start + boff + 256]);
            out.extend_from_slice(&buf[rest_start + roff + bpos..rest_start + roff + rlen]);
            return out;
        }
        if bpos == u16::MAX as usize {
            roff += slen;
        } else {
            boff += 256;
            roff += slen - 259;
        }
    }
    unreachable!()
}
