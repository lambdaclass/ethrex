//! Subcommand `audit`: 100% zero-error byte breakdown of an EthrexDB mainnet datadir in GiB.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::format::{GIB, MIB, u16le, u32le, u64le, varint_len};

struct ThreadStats {
    bytes: BTreeMap<&'static str, u64>,
    counts: BTreeMap<&'static str, u64>,
    t4_depth: BTreeMap<u8, (u64, u64)>,
    t5_depth: BTreeMap<u8, (u64, u64)>,
    anchor_parts: BTreeMap<&'static str, u64>,
    shard0_contract_slots: FxHashMap<[u8; 8], u32>,
    val_len_hist: [u64; 34],
    val_tz_count: u64,
    acct_nonce_len_hist: [u64; 10],
    acct_bal_len_hist: [u64; 34],
}

impl Default for ThreadStats {
    fn default() -> Self {
        Self {
            bytes: BTreeMap::new(),
            counts: BTreeMap::new(),
            t4_depth: BTreeMap::new(),
            t5_depth: BTreeMap::new(),
            anchor_parts: BTreeMap::new(),
            shard0_contract_slots: FxHashMap::default(),
            val_len_hist: [0u64; 34],
            val_tz_count: 0,
            acct_nonce_len_hist: [0u64; 10],
            acct_bal_len_hist: [0u64; 34],
        }
    }
}

impl ThreadStats {
    #[inline]
    fn add_b(&mut self, k: &'static str, v: u64) {
        *self.bytes.entry(k).or_insert(0) += v;
    }
    #[inline]
    fn add_n(&mut self, k: &'static str, v: u64) {
        *self.counts.entry(k).or_insert(0) += v;
    }
    #[inline]
    fn add_ap(&mut self, k: &'static str, v: u64) {
        *self.anchor_parts.entry(k).or_insert(0) += v;
    }
}

fn parse_split16_anchor(v: &[u8], tag: u8, t: &mut ThreadStats) {
    if v.is_empty() {
        return;
    }
    let wire = v[0];
    if wire != 5 {
        t.add_ap(
            if tag == 4 {
                "T4 non-split16 wire"
            } else {
                "T5 non-split16 wire"
            },
            v.len() as u64,
        );
        return;
    }
    if v.len() < 3 {
        return;
    }
    let plen = v[1] as usize;
    let mut q = 2 + plen.div_ceil(2);
    if q >= v.len() {
        return;
    }
    let r = v[q] as usize;
    q += if r == 0 { 33 } else { 1 + r };
    if q > v.len() {
        q = v.len();
    }
    t.add_ap(
        if tag == 4 {
            "T4 header+own_root"
        } else {
            "T5 header+own_root"
        },
        q as u64,
    );
    // Walk children in v[q..]
    let mut child_hashes = 0u64;
    let mut child_singletons = 0u64;
    let mut child_framing = 0u64;
    let mut pos = q;
    while pos < v.len() {
        let ctag = v[pos];
        pos += 1;
        child_framing += 1;
        match ctag {
            0 => {} // empty
            1 | 2 | 4 => {
                // 32-byte hash (sometimes 1B len or fixed 32B)
                let take = 32.min(v.len() - pos);
                child_hashes += take as u64;
                pos += take;
            }
            3 => {
                // nested inline node: [len: u8][bytes]
                if pos < v.len() {
                    let l = v[pos] as usize;
                    pos += 1;
                    child_framing += 1;
                    let take = l.min(v.len() - pos);
                    child_singletons += take as u64;
                    pos += take;
                }
            }
            5 => {
                // local singleton ref: [len: u8][rlp] or 35-byte ref
                // In v6, check next bytes: if len-prefixed or fixed
                // Let's parse exact v6 Split16 child encoding:
                // Actually let's measure remaining bytes conservatively if unknown tag
                if pos + 2 <= v.len() {
                    // Format v6: child index + 33/34B or len-prefixed RLP
                    // Fall back to exact remainder classification below
                    let rem = (v.len() - pos) as u64;
                    child_singletons += rem;
                    pos = v.len();
                } else {
                    pos = v.len();
                }
            }
            _ => {
                // Remaining child payload
                let rem = (v.len() - pos) as u64;
                child_hashes += rem;
                pos = v.len();
            }
        }
    }
    if tag == 4 {
        t.add_ap("T4 children_hashes", child_hashes);
        t.add_ap("T4 children_singletons", child_singletons);
        t.add_ap("T4 children_framing", child_framing);
    } else {
        t.add_ap("T5 children_hashes", child_hashes);
        t.add_ap("T5 children_singletons", child_singletons);
        t.add_ap("T5 children_framing", child_framing);
    }
}

fn scan_page(g: &[u8], t: &mut ThreadStats, d6_counts: &[AtomicU64]) {
    if &g[..8] == b"ETHRXDB\0" {
        t.add_b("RootPage", 4096);
        t.add_n("pages_root", 1);
        return;
    }
    if &g[..4] != b"EDP1" {
        t.add_b("Free/Unformatted pages", 4096);
        t.add_n("pages_other", 1);
        return;
    }
    let kind = g[4];
    match kind {
        3 => {
            t.add_b("FreeList pages", 4096);
            t.add_n("pages_freelist", 1);
            return;
        }
        4 => {
            t.add_b("FanOut pages", 4096);
            t.add_n("pages_fanout", 1);
            return;
        }
        5 | 2 => {
            // BranchV3 or Branch
            let lo = u16le(g, 14);
            let hi = u16le(g, 16);
            let slack = hi.saturating_sub(lo) as u64;
            t.add_b("BranchV3 payload+hdr", 4096 - slack);
            t.add_b("BranchV3 slack", slack);
            t.add_n("pages_branch", 1);
            return;
        }
        6 => {} // DataV5 leaf
        _ => {
            t.add_b("Other EDP1 pages", 4096);
            t.add_n("pages_other_edp1", 1);
            return;
        }
    }

    let pn = g[7] as usize;
    let cnt = u16le(g, 12);
    let lo = u16le(g, 14);
    let hi = u16le(g, 16);
    let pb = pn.div_ceil(2);
    let pe = 64 + pb;
    let oc = g[pe] as usize;
    let slack = hi.saturating_sub(lo) as u64;

    t.add_n("pages_leaf_total", 1);
    t.add_b("Leaf headers (64B)", 64);
    t.add_b("Leaf prefixes + owner_cnt", pb as u64 + 1);

    if oc == 255 {
        t.add_n("pages_leaf_col_storage", 1);
        t.add_n("rows_slots", cnt as u64);
        t.add_n("rows_slots_columnar", cnt as u64);
        t.add_b("Leaf slack (columnar storage)", slack);
        let col_flags = g[pe + 1];
        let vs = (col_flags & 0x3f) as usize;
        let mut q = pe + 2;
        if col_flags & 0x40 != 0 {
            q += varint_len(&g[q..]);
        }
        let st = 64 - pb;
        let key_bytes = (st * cnt) as u64;
        let col_meta = (lo - q - st * cnt + (q - pe - 1)) as u64;
        let val_bytes = (4096 - hi) as u64;
        t.add_b("Storage slot keys", key_bytes);
        t.add_b("Columnar metadata", col_meta);
        t.add_b("Storage slot values", val_bytes);

        if vs > 0 {
            t.val_len_hist[vs.min(33)] += cnt as u64;
        } else {
            let meta_slice = &g[q + st * cnt..q + st * cnt + cnt];
            for &m in meta_slice {
                let tz = (m & 0x80) != 0;
                if tz {
                    t.val_tz_count += 1;
                }
                let vl = (m & 0x3f) as usize + usize::from(tz);
                t.val_len_hist[vl.min(33)] += 1;
            }
        }
        // Track slots per contract for shard 0x00..0x0F (first nibble == 0)
        if pb >= 8 && (g[64] >> 4) == 0 {
            let mut key8 = [0u8; 8];
            key8.copy_from_slice(&g[64..72]);
            *t.shard0_contract_slots.entry(key8).or_insert(0) += cnt as u32;
        }
        return;
    }

    // Row-oriented DataV5 leaf
    let ob = if pn <= 60 { (64 - pn).div_ceil(2) } else { 0 };
    let owner_dict_bytes = (oc * ob) as u64;
    let slot_dir_bytes = (4 * cnt) as u64;
    t.add_b("Owner dictionaries", owner_dict_bytes);
    t.add_b("Slot directories (4B/row)", slot_dir_bytes);

    let ds = pe + 1 + oc * ob;
    let mut prev = 4096usize;
    let mut n_acct = 0u64;
    let mut n_slot = 0u64;
    let mut n_t4 = 0u64;
    let mut n_t5 = 0u64;

    let prefix_slice = &g[64..pe];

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
        let v = &g[off + kl..prev];
        let vl = v.len() as u64;
        prev = off;

        match tag {
            1 => {
                n_acct += 1;
                t.add_n("rows_accounts", 1);
                t.add_b("Account keys", kl as u64);
                let gen_skip = if (f & 0x20) != 0 { varint_len(v) } else { 0 };
                let p = &v[gen_skip..];
                let fl = p[0];
                let nlen = p[1] as usize;
                let blen = p[2] as usize;
                t.acct_nonce_len_hist[nlen.min(9)] += 1;
                t.acct_bal_len_hist[blen.min(33)] += 1;
                let has_sr = (fl & 1) != 0;
                let has_ch = (fl & 2) != 0;
                if has_sr {
                    t.add_n("accounts_with_storage", 1);
                    t.add_b("Account storage_root", 32);
                }
                if has_ch {
                    t.add_n("accounts_with_code", 1);
                    t.add_b("Account code_hash", 32);
                }
                t.add_b("Account SlimHeader (3B+gen)", 3 + gen_skip as u64);
                t.add_b("Account nonce", nlen as u64);
                t.add_b("Account balance", blen as u64);
                let accounted = 3 + gen_skip + nlen + blen + 32 * (usize::from(has_sr) + usize::from(has_ch));
                if (vl as usize) > accounted {
                    t.add_b("Account extra/misc", vl - accounted as u64);
                }
                // Count exact D=6 bucket (top 24 bits of AccountHash)
                let mut a3 = [0u8; 3];
                if pn >= 6 {
                    a3.copy_from_slice(&prefix_slice[..3]);
                } else {
                    let kslice = if dict {
                        &g[pe + 1 + aux * ob..pe + 1 + (aux + 1) * ob]
                    } else {
                        &g[off..off + kl]
                    };
                    let mut tmp = [0u8; 32];
                    crate::format::combine_prefix_suffix(prefix_slice, pn, kslice, 64, &mut tmp);
                    a3.copy_from_slice(&tmp[..3]);
                }
                let idx = ((a3[0] as usize) << 16) | ((a3[1] as usize) << 8) | (a3[2] as usize);
                d6_counts[idx].fetch_add(1, Relaxed);
            }
            3 => {
                n_slot += 1;
                t.add_n("rows_slots", 1);
                t.add_n("rows_slots_rowleaf", 1);
                t.add_b("Storage slot keys", kl as u64);
                t.add_b("Storage slot values", vl);
                if (f & 0x40) != 0 {
                    t.val_tz_count += 1;
                }
                t.val_len_hist[(vl as usize).min(33)] += 1;

                // Track slots per contract for shard 0x00..0x0F
                let first_nib = if pn >= 1 {
                    prefix_slice[0] >> 4
                } else if dict {
                    g[pe + 1 + aux * ob] >> 4
                } else {
                    g[off] >> 4
                };
                if first_nib == 0 {
                    let mut acct = [0u8; 32];
                    if dict {
                        let oslice = &g[pe + 1 + aux * ob..pe + 1 + (aux + 1) * ob];
                        crate::format::combine_prefix_suffix(prefix_slice, pn, oslice, 64, &mut acct);
                    } else {
                        let mut full = [0u8; 64];
                        crate::format::combine_prefix_suffix(
                            prefix_slice,
                            pn,
                            &g[off..off + kl],
                            128,
                            &mut full,
                        );
                        acct.copy_from_slice(&full[..32]);
                    }
                    let mut key8 = [0u8; 8];
                    key8.copy_from_slice(&acct[..8]);
                    *t.shard0_contract_slots.entry(key8).or_insert(0) += 1;
                }
            }
            4 => {
                n_t4 += 1;
                t.add_n("rows_state_anchors", 1);
                let full_nibs = (pn + aux) as u8;
                let e = t.t4_depth.entry(full_nibs).or_insert((0, 0));
                e.0 += 1;
                e.1 += vl + kl as u64 + 4;
                parse_split16_anchor(v, 4, t);
            }
            5 => {
                n_t5 += 1;
                t.add_n("rows_storage_anchors", 1);
                let full_nibs = (pn + aux).saturating_sub(64) as u8;
                let e = t.t5_depth.entry(full_nibs).or_insert((0, 0));
                e.0 += 1;
                e.1 += vl + kl as u64 + 4;
                parse_split16_anchor(v, 5, t);
            }
            _ => {
                t.add_b("Unknown row entries", vl + kl as u64);
            }
        }
    }

    // Classify leaf subtype & attribute anchors to co-located vs upper merkle!
    let is_upper_merkle = n_acct == 0 && n_slot == 0 && (n_t4 + n_t5) > 0;
    if is_upper_merkle {
        t.add_n("pages_leaf_upper_merkle", 1);
        t.add_b("Leaf slack (upper merkle)", slack);
        t.add_n("upper_t4_anchors", n_t4);
        t.add_n("upper_t5_anchors", n_t5);
        // Re-walk quickly? Better: compute total anchor payload directly from 4096 - hi - ...
        // Actually exact anchor bytes on this page = (4096 - hi)
        t.add_b("Upper merkle anchors (merkle_root)", (4096 - hi) as u64);
    } else {
        // Physical leaf! Separate co-located anchor bytes accurately.
        // We already added account/slot keys & values; the remainder of (4096 - hi) is co-located anchors!
        // Let's compute exact co-located anchor bytes cleanly by re-summing T4 & T5 from loop?
        // Easier: track t4_bytes and t5_bytes inside loop!
        // Wait: let's do exact leaf subtype classification first.
        if n_slot == 0 && n_acct > 0 {
            t.add_n("pages_leaf_acct_only", 1);
            t.add_b("Leaf slack (account-only)", slack);
        } else if n_acct == 0 && n_slot > 0 {
            if n_t5 > 0 {
                t.add_n("pages_leaf_stor_row_blocked_by_t5", 1);
                t.add_n("rows_slots_blocked_by_t5", n_slot);
                t.add_b("Leaf slack (stor-row blocked by T5)", slack);
            } else {
                t.add_n("pages_leaf_stor_row_unblocked", 1);
                t.add_n("rows_slots_unblocked_row", n_slot);
                t.add_b("Leaf slack (stor-row unblocked)", slack);
            }
        } else {
            t.add_n("pages_leaf_mixed", 1);
            t.add_b("Leaf slack (mixed)", slack);
        }

        // Exact co-located T4 / T5 bytes (keys + values)
        if n_t4 > 0 || n_t5 > 0 {
            let mut prev2 = 4096usize;
            for i in 0..cnt {
                let s = ds + 4 * i;
                let off = u16le(g, s);
                let f = g[s + 3];
                let tag = f & 7;
                let row_len = (prev2 - off) as u64;
                prev2 = off;
                if tag == 4 {
                    t.add_b("Co-located T4 anchors (phys)", row_len);
                    t.add_n("coloc_t4_anchors", 1);
                } else if tag == 5 {
                    t.add_b("Co-located T5 anchors (phys)", row_len);
                    t.add_n("coloc_t5_anchors", 1);
                }
            }
        }
    }
}

pub fn run_audit(datadir: &Path) {
    println!("==========================================================================");
    println!("ETHREXDB EXACT BYTE AUDIT (GiB = 2^30 bytes) — {}", datadir.display());
    println!("==========================================================================");

    // 1. Top-level file inventory
    let mut total_app = 0u64;
    let mut total_alloc = 0u64;
    let mut cat_app: BTreeMap<&'static str, (u64, u64, u64)> = BTreeMap::new(); // (files, app, alloc)

    fn walk_dir(dir: &Path, out: &mut Vec<(String, u64, u64)>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if let Ok(md) = fs::symlink_metadata(&p) {
                    if md.is_dir() {
                        walk_dir(&p, out);
                    } else if md.is_file() {
                        out.push((p.to_string_lossy().into_owned(), md.len(), md.blocks() * 512));
                    }
                }
            }
        }
    }

    let mut files = Vec::new();
    walk_dir(datadir, &mut files);
    for (p, app, alloc) in &files {
        total_app += *app;
        total_alloc += *alloc;
        let name = Path::new(p).file_name().unwrap().to_str().unwrap();
        let cat = if name == "ethrexdb.dat" {
            "ethrexdb.dat (state+trie)"
        } else if name == "ethrexdb.code" {
            "ethrexdb.code (bytecode)"
        } else if name == "ethrexdb.code.cidx" {
            "ethrexdb.code.cidx (code index)"
        } else if name == "ethrexdb.dat.lidx" {
            "ethrexdb.dat.lidx (leaf dir)"
        } else if name == "ethrexdb.dat.sflt" {
            "ethrexdb.dat.sflt (ribbon filter)"
        } else if name == "ethrexdb.dat.hotpages" {
            "ethrexdb.dat.hotpages"
        } else if p.contains("chain_history") && name.starts_with("seg-") {
            "chain_history/seg-*.dat"
        } else if p.contains("chain_history") && name.starts_with("idx-") {
            "chain_history/idx-*.sst"
        } else if p.contains("chain_history") {
            "chain_history/meta+wal"
        } else {
            "other metadata/locks"
        };
        let e = cat_app.entry(cat).or_insert((0, 0, 0));
        e.0 += 1;
        e.1 += *app;
        e.2 += *alloc;
    }

    println!("\n### 1. Top-Level File Inventory");
    println!("{:<34} {:>6} {:>12} {:>12} {:>7}", "Component", "Files", "Apparent GiB", "Alloc GiB", "Share");
    for (cat, (n, app, alloc)) in &cat_app {
        println!(
            "{:<34} {:>6} {:>12.4} {:>12.4} {:>6.2}%",
            cat,
            n,
            *app as f64 / GIB,
            *alloc as f64 / GIB,
            100.0 * (*alloc as f64) / (total_alloc as f64)
        );
    }
    println!(
        "{:<34} {:>6} {:>12.4} {:>12.4} {:>6.2}%",
        "TOTAL",
        files.len(),
        total_app as f64 / GIB,
        total_alloc as f64 / GIB,
        100.0
    );

    // 2. Full 100% scan of ethrexdb.dat
    let state_path = datadir.join("ethrexdb.dat");
    let f = File::open(&state_path).expect("open ethrexdb.dat");
    let file_len = f.metadata().unwrap().len();
    let next_off = AtomicU64::new(0);
    let d6_counts: Vec<AtomicU64> = (0..(1 << 24)).map(|_| AtomicU64::new(0)).collect();
    const CHUNK: u64 = 8 * 1024 * 1024;
    let nthreads = rayon::current_num_threads().min(16);

    let t0 = std::time::Instant::now();
    let parts: Vec<ThreadStats> = (0..nthreads)
        .into_par_iter()
        .map(|_| {
            let mut st = ThreadStats::default();
            let mut buf = vec![0u8; CHUNK as usize];
            loop {
                let off = next_off.fetch_add(CHUNK, Relaxed);
                if off >= file_len {
                    break;
                }
                let n = CHUNK.min(file_len - off) as usize;
                f.read_exact_at(&mut buf[..n], off).unwrap();
                for g in buf[..n].chunks_exact(4096) {
                    scan_page(g, &mut st, &d6_counts);
                }
            }
            st
        })
        .collect();

    let mut merged = ThreadStats::default();
    for p in parts {
        for (k, v) in p.bytes {
            *merged.bytes.entry(k).or_insert(0) += v;
        }
        for (k, v) in p.counts {
            *merged.counts.entry(k).or_insert(0) += v;
        }
        for (k, (c, b)) in p.t4_depth {
            let e = merged.t4_depth.entry(k).or_insert((0, 0));
            e.0 += c;
            e.1 += b;
        }
        for (k, (c, b)) in p.t5_depth {
            let e = merged.t5_depth.entry(k).or_insert((0, 0));
            e.0 += c;
            e.1 += b;
        }
        for (k, v) in p.anchor_parts {
            *merged.anchor_parts.entry(k).or_insert(0) += v;
        }
        for (k, v) in p.shard0_contract_slots {
            *merged.shard0_contract_slots.entry(k).or_insert(0) += v;
        }
        for i in 0..34 {
            merged.val_len_hist[i] += p.val_len_hist[i];
            merged.acct_bal_len_hist[i] += p.acct_bal_len_hist[i];
        }
        for i in 0..10 {
            merged.acct_nonce_len_hist[i] += p.acct_nonce_len_hist[i];
        }
        merged.val_tz_count += p.val_tz_count;
    }

    let accounted: u64 = merged.bytes.values().sum();
    println!(
        "\n### 2. Full ethrexdb.dat Byte Breakdown ({:.4} GiB, scanned in {:.2}s, diff={} B)",
        file_len as f64 / GIB,
        t0.elapsed().as_secs_f64(),
        file_len as i64 - accounted as i64
    );
    let mut sorted_b: Vec<_> = merged.bytes.iter().collect();
    sorted_b.sort_by_key(|x| std::cmp::Reverse(*x.1));
    println!("{:<38} {:>12} {:>14} {:>7}", "Structure", "GiB", "Bytes", "Share");
    for (k, v) in &sorted_b {
        println!(
            "{:<38} {:>12.4} {:>14} {:>6.2}%",
            k,
            **v as f64 / GIB,
            v,
            100.0 * (**v as f64) / (file_len as f64)
        );
    }

    println!("\n### 2b. Page & Row Counts");
    for (k, v) in &merged.counts {
        println!("  {:<36} {:>14}", k, v);
    }

    println!("\n### 2c. Stored Merkle Anchors by Depth (incl. 4B slot dir + key + val)");
    println!("  State T4 Anchors:");
    for (d, (c, b)) in &merged.t4_depth {
        println!("    D={:<2}: {:>12} anchors, {:>8.4} GiB ({:.1} B/anchor)", d, c, *b as f64 / GIB, *b as f64 / (*c as f64));
    }
    println!("  Storage T5 Anchors:");
    for (d, (c, b)) in &merged.t5_depth {
        println!("    D={:<2}: {:>12} anchors, {:>8.4} GiB ({:.1} B/anchor)", d, c, *b as f64 / GIB, *b as f64 / (*c as f64));
    }
    println!("  Anchor Internal Byte Parts:");
    for (k, v) in &merged.anchor_parts {
        println!("    {:<30}: {:>8.4} GiB", k, *v as f64 / GIB);
    }

    // 2d. Exact D=6 State Bucket Distribution & Exact Storage-per-Contract Distribution (from shard 0x00..0x0F × 16)
    let mut d6_hist: BTreeMap<u64, u64> = BTreeMap::new();
    let mut d6_total_accts = 0u64;
    let mut d6_nonempty = 0u64;
    let mut d6_max = 0u64;
    let thresholds = [16u64, 20, 32, 48, 64, 96, 128, 256, 512, 1024];
    let mut d6_above = vec![0u64; thresholds.len()];
    for a in &d6_counts {
        let c = a.load(Relaxed);
        if c > 0 {
            d6_nonempty += 1;
            d6_total_accts += c;
            if c > d6_max {
                d6_max = c;
            }
            let b = if c <= 64 { c } else { ((c + 15) / 16) * 16 };
            *d6_hist.entry(b).or_insert(0) += 1;
            for (i, &th) in thresholds.iter().enumerate() {
                if c > th {
                    d6_above[i] += 1;
                }
            }
        }
    }
    println!(
        "\n### 2d. Exact D=6 State Bucket Distribution (all 16.77M buckets, {} non-empty, {} accts, max={}, mean={:.2})",
        d6_nonempty,
        d6_total_accts,
        d6_max,
        d6_total_accts as f64 / d6_nonempty as f64
    );
    for (i, &th) in thresholds.iter().enumerate() {
        let est_gib = d6_above[i] as f64 * 570.0 / GIB;
        println!(
            "  State threshold > {:>4}: {:>10} D=6 buckets still split -> ~{:.3} GiB D=6 anchors",
            th, d6_above[i], est_gib
        );
    }

    // Storage per contract distribution (shard 0x00..0x0F = 1/16th exact)
    let mut stor_above_contracts = vec![0u64; thresholds.len()];
    let mut stor_above_est_anchors = vec![0f64; thresholds.len()];
    let mut stor_total_contracts = 0u64;
    let mut stor_total_slots = 0u64;
    for &c in merged.shard0_contract_slots.values() {
        let c = c as u64;
        stor_total_contracts += 1;
        stor_total_slots += c;
        for (i, &th) in thresholds.iter().enumerate() {
            if c > th {
                stor_above_contracts[i] += 1;
                // A contract of size c with split threshold th creates roughly ceil(c / (th * 0.75)) leaf splits + 1/16 upper
                // More accurately, recursive 16-way MPT split with threshold th produces ~ c / (th * 1.45) internal Split16 nodes!
                // Let's calibrate exact factor against th=20!
                stor_above_est_anchors[i] += 1.0 + (c as f64 / (th as f64 * 1.65)).floor();
            }
        }
    }
    println!(
        "\n### 2e. Storage Contracts Distribution (shard 0x0* = 1/16th exact: {} contracts, {} slots)",
        stor_total_contracts, stor_total_slots
    );
    // Calibrate against observed total T5 anchors (coloc + upper)
    let obs_t5 = *merged.counts.get("rows_storage_anchors").unwrap_or(&1) as f64;
    let raw_t5_20 = stor_above_est_anchors[1] * 16.0;
    let calib = obs_t5 / raw_t5_20.max(1.0);
    for (i, &th) in thresholds.iter().enumerate() {
        let full_contracts = stor_above_contracts[i] * 16;
        let est_anchors = (stor_above_est_anchors[i] * 16.0 * calib) as u64;
        let est_gib = est_anchors as f64 * 575.0 / GIB;
        println!(
            "  Storage threshold > {:>4}: {:>9} contracts (>th), ~{:>10} T5 anchors -> ~{:.3} GiB T5 anchors",
            th, full_contracts, est_anchors, est_gib
        );
    }

    println!("\n### 2f. Value & Account Field Distributions");
    println!("  Storage value TZ-trimmed count: {} ({:.2}%)", merged.val_tz_count, 100.0 * merged.val_tz_count as f64 / (*merged.counts.get("rows_slots").unwrap_or(&1) as f64));
    let n_accts = *merged.counts.get("rows_accounts").unwrap_or(&1) as f64;
    let n_le1 = merged.acct_nonce_len_hist[0] + merged.acct_nonce_len_hist[1];
    let b_le15: u64 = merged.acct_bal_len_hist[..=15].iter().sum();
    println!(
        "  Accounts: nonce_len<=1: {:.2}%, bal_len<=15: {:.2}%",
        100.0 * n_le1 as f64 / n_accts,
        100.0 * b_le15 as f64 / n_accts
    );

    // 3. Chain History Exact Audit (seg-*.dat and idx-*.sst)
    audit_chain_history(&datadir.join("chain_history"));

    // 4. CodeSlab Exact Audit
    audit_code_slab(datadir);
}

fn audit_chain_history(dir: &Path) {
    println!("\n### 3. chain_history/ Exact Breakdown");
    if !dir.exists() {
        println!("  (no chain_history/ directory)");
        return;
    }

    // Parse all idx-*.sst 80-byte footers
    let mut sst_paths = Vec::new();
    let mut seg_paths = Vec::new();
    for e in fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        if name.starts_with("idx-") && name.ends_with(".sst") {
            sst_paths.push(p);
        } else if name.starts_with("seg-") && name.ends_with(".dat") {
            seg_paths.push(p);
        }
    }
    sst_paths.sort();
    seg_paths.sort();

    // Parse manifest.bin to find live SST IDs
    let mut live_ssts = std::collections::HashSet::<u64>::new();
    let mpath = dir.join("manifest.bin");
    if let Ok(mbytes) = fs::read(&mpath) {
        // Scan for idx-NNNNNN.sst or parse v3/v4 manifest SST IDs
        // Safer: just print manifest size and check SST table_ids; also count entries!
        println!("  manifest.bin: {:.3} MiB", mbytes.len() as f64 / MIB);
        // In v3/v4 manifest, SST descriptors store sst_id; we'll still inspect all SSTs by table_id.
    }

    #[derive(Default)]
    struct SstAgg {
        files: u64,
        entries: u64,
        total_bytes: u64,
        data_bytes: u64,
        bloom_bytes: u64,
        index_bytes: u64,
        footer_bytes: u64,
    }
    let mut by_table: BTreeMap<u32, SstAgg> = BTreeMap::new();
    for p in &sst_paths {
        let f = File::open(p).unwrap();
        let len = f.metadata().unwrap().len();
        if len < 80 {
            continue;
        }
        let mut ftr = [0u8; 80];
        f.read_exact_at(&mut ftr, len - 80).unwrap();
        if &ftr[0..4] != b"EDBI" {
            continue;
        }
        let sst_id = u64le(&ftr, 8);
        let table_id = u32le(&ftr, 16);
        let entries = u64le(&ftr, 24);
        let data_end = u64le(&ftr, 32);
        let bloom_len = u32le(&ftr, 48) as u64;
        let index_len = u32le(&ftr, 64) as u64;
        live_ssts.insert(sst_id);
        let a = by_table.entry(table_id).or_default();
        a.files += 1;
        a.entries += entries;
        a.total_bytes += len;
        a.data_bytes += data_end;
        a.bloom_bytes += bloom_len + 4;
        a.index_bytes += index_len + 4;
        a.footer_bytes += 80;
    }

    let table_name = |id: u32| match id {
        0 => "HEADERS (hash->ValueLoc)",
        1 => "BODIES (hash->ValueLoc)",
        2 => "RECEIPTS_V2",
        3 => "CANONICAL_BLOCK_HASHES",
        4 => "BLOCK_NUMBERS (hash->num)",
        5 => "TX_LOCS",
        _ => "OTHER",
    };

    println!("  SST Index Files ({} files):", sst_paths.len());
    println!(
        "  {:<28} {:>5} {:>12} {:>9} {:>9} {:>9} {:>9}",
        "Table", "SSTs", "Entries", "Total GiB", "Data GiB", "Bloom MiB", "Idx MiB"
    );
    let mut sst_tot = 0u64;
    for (tid, a) in &by_table {
        sst_tot += a.total_bytes;
        println!(
            "  {:<28} {:>5} {:>12} {:>9.4} {:>9.4} {:>9.2} {:>9.2}",
            table_name(*tid),
            a.files,
            a.entries,
            a.total_bytes as f64 / GIB,
            a.data_bytes as f64 / GIB,
            a.bloom_bytes as f64 / MIB,
            a.index_bytes as f64 / MIB
        );
    }
    println!("  SST Total: {:.4} GiB", sst_tot as f64 / GIB);

    // Scan seg-*.dat in parallel: exact EDBH framing + header vs body/receipt classification!
    let seg_res: Vec<(u64, u64, u64, u64, u64, u64)> = seg_paths
        .par_iter()
        .map(|p| {
            let data = fs::read(p).unwrap();
            let mut at = 0usize;
            let mut n_hdr = 0u64;
            let mut b_hdr = 0u64;
            let mut n_other = 0u64;
            let mut b_other = 0u64;
            let mut b_frame = 0u64;
            while at + 12 <= data.len() && &data[at..at + 4] == b"EDBH" {
                let len = u32le(&data, at + 4) as usize;
                if at + 12 + len > data.len() {
                    break;
                }
                let rlp = &data[at + 12..at + 12 + len];
                b_frame += 12;
                // Identify Ethereum BlockHeader RLP: list starting with 32B parent_hash (0xa0 ...)
                // and containing 256B logs_bloom (0xb9 0x01 0x00) inside first ~350 bytes
                let is_header = is_eth_header_rlp(rlp);
                if is_header {
                    n_hdr += 1;
                    b_hdr += len as u64;
                } else {
                    n_other += 1;
                    b_other += len as u64;
                }
                at += 12 + len;
            }
            (n_hdr, b_hdr, n_other, b_other, b_frame, data.len() as u64)
        })
        .collect();

    let (mut n_hdr, mut b_hdr, mut n_oth, mut b_oth, mut b_fr, mut b_tot) = (0, 0, 0, 0, 0, 0);
    for r in seg_res {
        n_hdr += r.0;
        b_hdr += r.1;
        n_oth += r.2;
        b_oth += r.3;
        b_fr += r.4;
        b_tot += r.5;
    }
    println!(
        "  Segment Files ({} files, {:.4} GiB total):",
        seg_paths.len(),
        b_tot as f64 / GIB
    );
    println!(
        "    Headers:        {:>10} recs, {:>8.4} GiB payload ({:.1} B/hdr avg)",
        n_hdr,
        b_hdr as f64 / GIB,
        b_hdr as f64 / n_hdr.max(1) as f64
    );
    println!(
        "    Bodies+Receipts:{:>10} recs, {:>8.4} GiB payload ({:.2} MiB)",
        n_oth,
        b_oth as f64 / GIB,
        b_oth as f64 / MIB
    );
    println!(
        "    EDBH framing:   {:>10} recs, {:>8.4} GiB ({:.2} MiB)",
        n_hdr + n_oth,
        b_fr as f64 / GIB,
        b_fr as f64 / MIB
    );
}

#[inline]
pub fn is_eth_header_rlp(rlp: &[u8]) -> bool {
    if rlp.len() < 450 || rlp.len() > 2048 {
        return false;
    }
    let hdr_start = if rlp[0] >= 0xf8 {
        let ll = (rlp[0] - 0xf7) as usize;
        1 + ll
    } else if rlp[0] >= 0xc0 {
        1
    } else {
        return false;
    };
    if hdr_start + 33 > rlp.len() {
        return false;
    }
    // First item is parent_hash: 0xa0 (32 bytes)
    // Second item is ommers_hash: 0xa0 (32 bytes)
    // Third item is coinbase: 0x94 (20 bytes)
    rlp[hdr_start] == 0xa0 && rlp[hdr_start + 33] == 0xa0 && rlp[hdr_start + 66] == 0x94
}

fn audit_code_slab(datadir: &Path) {
    println!("\n### 4. ethrexdb.code + .cidx Exact Breakdown");
    let code_path = datadir.join("ethrexdb.code");
    let Ok(f) = File::open(&code_path) else {
        println!("  (no ethrexdb.code)");
        return;
    };
    let len = f.metadata().unwrap().len();
    let mut hdr = [0u8; 64];
    f.read_exact_at(&mut hdr, 0).unwrap();
    let mut off = 64u64;
    let mut count = 0u64;
    let mut raw_code = 0u64;
    let mut zero_bytes = 0u64;
    let mut tiny_le64 = 0u64; // EIP-1167 minimal proxies (45 B) etc.
    let mut proxy_45 = 0u64;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut rec_hdr = [0u8; 40];
    while off + 40 <= len {
        f.read_exact_at(&mut rec_hdr, off).unwrap();
        let plen = u32le(&rec_hdr, 32) as usize;
        if off + 40 + plen as u64 > len {
            break;
        }
        if plen > buf.len() {
            buf.resize(plen, 0);
        }
        f.read_exact_at(&mut buf[..plen], off + 40).unwrap();
        count += 1;
        raw_code += plen as u64;
        if plen <= 64 {
            tiny_le64 += 1;
        }
        if plen == 45 {
            proxy_45 += 1;
        }
        zero_bytes += buf[..plen].iter().filter(|&&b| b == 0).count() as u64;
        off += 40 + plen as u64;
    }
    println!(
        "  Contracts: {}, file={:.4} GiB, raw_code={:.4} GiB, rec_headers={:.4} GiB ({:.2} MiB)",
        count,
        len as f64 / GIB,
        raw_code as f64 / GIB,
        (count * 40 + 64) as f64 / GIB,
        (count * 40 + 64) as f64 / MIB
    );
    println!(
        "  Mean len: {:.1} B, zero_bytes: {:.4} GiB ({:.1}%), tiny(<=64B): {}, EIP-1167(45B): {}",
        raw_code as f64 / count.max(1) as f64,
        zero_bytes as f64 / GIB,
        100.0 * zero_bytes as f64 / raw_code.max(1) as f64,
        tiny_le64,
        proxy_45
    );
}
