// Offline size accounting for an already checked, immutable format-6 snapshot.
// Deliberately rejects layouts outside this dataset. This is not a verifier.
use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::FileExt,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
const P: usize = 4096;
fn u(b: &[u8], i: usize) -> usize {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap()) as usize
}
fn w(b: &[u8], i: usize) -> usize {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) as usize
}
fn var(v: &[u8]) -> usize {
    1 + v.iter().position(|b| b & 128 == 0).unwrap()
}
fn read(f: &File, id: usize) -> [u8; P] {
    let mut b = [0; P];
    f.read_exact_at(&mut b, (id * P) as u64).unwrap();
    b
}
fn classify(f: &File) -> Vec<u8> {
    let mut root = read(f, 0);
    let alt = read(f, 1);
    if &alt[..7] == b"ETHRXDB" && w(&alt, 16) > w(&root, 16) {
        root = alt
    }
    assert_eq!(&root[..7], b"ETHRXDB");
    let mut kinds = vec![0; w(&root, 184)];
    assert_eq!(kinds.len() * P, f.metadata().unwrap().len() as usize);
    kinds[..2].fill(1);
    let mut p = w(&root, 168);
    while p != 0 {
        let b = read(f, p);
        assert_eq!(b[4], 3);
        assert_eq!(kinds[p], 0);
        kinds[p] = 2;
        for i in 0..u(&b, 12) {
            let a = w(&b, 64 + 24 * i);
            for k in &mut kinds[a..a + w(&b, 72 + 24 * i)] {
                assert_eq!(*k, 0);
                *k = 3
            }
        }
        p = w(&b, 40)
    }
    for (tree, r) in [(4, 152), (5, 192)] {
        let top = w(&root, r);
        let mut todo = vec![top];
        assert_eq!(kinds[top], 0);
        kinds[top] = tree;
        while let Some(p) = todo.pop() {
            let b = read(f, p);
            assert_eq!(w(&b, 24), p);
            let mut push = |q: usize| {
                assert_eq!(kinds[q], 0);
                kinds[q] = tree;
                if b[4] == 4 || b[6] != 1 {
                    todo.push(q)
                }
            };
            let id = |o: usize| {
                let mut x = [0; 8];
                x[..6].copy_from_slice(&b[o..o + 6]);
                usize::from_le_bytes(x)
            };
            match b[4] {
                4 => {
                    for i in 0..256 {
                        let c = id(64 + i * 12);
                        if c > 0 {
                            push(c)
                        }
                    }
                }
                5 => {
                    push(w(&b, 40));
                    for i in 0..u(&b, 12) {
                        let s = 64 + (b[7] as usize).div_ceil(2) + 4 * i;
                        push(id(u(&b, s) + (b[s + 2] as usize).div_ceil(2)))
                    }
                }
                6 => {}
                _ => panic!(),
            }
        }
    }
    assert!(!kinds.contains(&0));
    kinds
}
mod codec;
#[derive(Default)]
struct Stats {
    sums: [HashMap<&'static str, usize>; 6],
    codes: HashMap<[u8; 32], usize>,
    sample: Vec<[u8; 32]>,
    decode: Vec<u128>,
}
type Counts = HashMap<&'static str, usize>;
fn add(m: &mut Counts, k: &'static str, n: usize) {
    *m.entry(k).or_default() += n
}
#[derive(Default)]
struct Frame {
    original: Vec<u8>,
    decode: Vec<u128>,
    lengths: Vec<u8>,
    data: [Vec<u8>; 5],
}
fn class(n: u8) -> usize {
    match n {
        1..=8 => 0,
        9..=19 => 1,
        20 => 2,
        21..=31 => 3,
        32 => 4,
        _ => panic!(),
    }
}
impl Frame {
    fn finish(&mut self, m: &mut Counts) {
        if self.lengths.is_empty() {
            return;
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&self.lengths);

        for d in &mut self.data {
            buf.append(d)
        }
        add(m, "test.frame_count", 1);
        add(m, "test.raw", buf.len());
        let (bytes, ns) = codec::roundtrip(&buf);
        add(m, "test.zstd3", bytes);
        self.decode.push(ns);
        // Recover row order from just the row count and the verified frame.
        let (tags, data) = buf.split_at(self.lengths.len());
        let mut lengths = [0; 5];
        for &tag in tags {
            lengths[class(tag & 63)] += usize::from(tag & 63) + usize::from(tag >> 7);
        }
        let mut cursor = [0; 5];
        for i in 1..5 {
            cursor[i] = cursor[i - 1] + lengths[i - 1]
        }
        let mut raw = self.original.as_slice();
        for &tag in tags {
            let len = usize::from(tag & 63) + usize::from(tag >> 7);
            let start = &mut cursor[class(tag & 63)];
            assert_eq!(raw[0], tag);
            assert_eq!(&raw[1..1 + len], &data[*start..*start + len]);
            *start += len;
            raw = &raw[1 + len..];
        }
        assert!(raw.is_empty());
        self.original.clear();
        self.lengths.clear();
    }
    fn slot(&mut self, m: &mut Counts, v: &[u8], tz: bool) {
        let n = v.len() - tz as usize;
        assert!((1..=32).contains(&n));
        self.lengths.push(n as u8 | ((tz as u8) << 7));
        self.original.push(*self.lengths.last().unwrap());
        self.original.extend_from_slice(v);
        self.data[class(n as u8)].extend_from_slice(v);
        if self.lengths.len() == 1024 {
            self.finish(m)
        }
    }
}
fn slot_key(sample: &mut Vec<[u8; 32]>, b: &[u8], pn: usize, k: &[u8]) {
    // Take complete equivalence classes by the last five bits of the hash.
    let mut h = [0; 32];
    if pn % 2 == 0 {
        if k.last().copied().unwrap_or(b[127]) & 31 != 0 {
            return;
        }
        let p = (pn / 2).saturating_sub(32);
        h[..p].copy_from_slice(&b[96..96 + p]);
        h[p..].copy_from_slice(&k[k.len() + p - 32..]);
    } else {
        for i in 0..64 {
            let a = i + 64;
            let (s, j) = if a < pn { (&b[64..], a) } else { (k, a - pn) };
            h[i / 2] |= ((s[j / 2] >> (4 * (1 - j % 2))) & 15) << (4 * (1 - i % 2))
        }
        if h[31] & 31 != 0 {
            return;
        }
    }
    sample.push(h)
}
fn page(b: &[u8], t: &mut Stats, tree: usize, frame: &mut Frame) {
    let m = &mut t.sums[tree];
    if tree < 4 {
        add(m, "bytes.pages", P);
        return;
    }
    assert_eq!(&b[..4], b"EDP1");
    let (pn, n, lo, hi) = (b[7] as usize, u(b, 12), u(b, 14), u(b, 16));
    match b[4] {
        4 => return add(m, "bytes.fanout", P),
        5 => {
            add(m, "bytes.branch_slack", hi - lo);
            return add(m, "bytes.branch_used", P - hi + lo);
        }
        6 => {}
        _ => panic!(),
    }
    let pe = 64 + pn.div_ceil(2);
    let oc = b[pe] as usize;
    add(m, "bytes.leaf_header", 64);
    add(m, "bytes.prefix", pe - 64 + 1);
    if oc == 255 {
        add(m, "bytes.column_slack", hi - lo);
        add(m, "count.column", 1);
        add(m, "count.slots", n);
        let f = b[pe + 1];
        let s = pe + 2 + if f & 64 == 0 { 0 } else { var(&b[pe + 2..]) };
        let stride = 64 - pn / 2;
        let end = s + n * stride;
        add(m, "bytes.slot_keys", n * stride);
        add(m, "bytes.column_info", lo - end + s - pe - 1);
        let mut off = hi;
        for i in 0..n {
            let l = if f & 63 != 0 { f & 63 } else { b[end + i] };
            let size = (l & 63) as usize + (l >> 7) as usize;
            slot_key(
                &mut t.sample,
                b,
                pn,
                &b[s + i * stride..s + (i + 1) * stride],
            );
            frame.slot(m, &b[off..off + size], l & 128 != 0);
            off += size;
        }
        assert_eq!(off, P);
        add(m, "bytes.slot_values", P - hi);
        return;
    }
    add(m, "bytes.row_slack", hi - lo);
    let owners = oc * if pn <= 60 { (64 - pn).div_ceil(2) } else { 0 };
    add(m, "bytes.owners", owners);
    let ds = pe + 1 + owners;
    assert_eq!(ds + n * 4, lo);
    let mut end = P;
    for i in 0..n {
        let s = ds + i * 4;
        let off = u(b, s);
        let f = b[s + 3];
        let tag = f & 7;
        let d = f & 8 != 0;
        let kl = match tag {
            1 if d => 0,
            3 if d => 32,
            1 => (64 - pn).div_ceil(2),
            3 => (128 - pn).div_ceil(2),
            _ => (b[s + 2] as usize).div_ceil(2),
        };
        let (k, v) = b[off..end].split_at(kl);
        end = off;
        if tag >= 4 {
            assert!(tag <= 5);
            add(m, if tag == 4 { "count.T4" } else { "count.T5" }, 1);
            add(
                m,
                if tag == 4 {
                    "bytes.T4_keys"
                } else {
                    "bytes.T5_keys"
                },
                kl,
            );
            add(
                m,
                if tag == 4 {
                    "bytes.T4_values"
                } else {
                    "bytes.T5_values"
                },
                v.len(),
            );
            add(m, "bytes.anchor_dir", 4);
            continue;
        }
        let gen = match f & 48 {
            16 => 0,
            32 => var(v),
            0 => 8,
            _ => panic!(),
        };
        add(m, "bytes.generation", gen);
        let v = &v[gen..];
        if tag == 3 {
            add(m, "count.slots", 1);
            add(m, "bytes.slot_dir", 4);
            add(m, "bytes.slot_keys", kl);
            add(m, "bytes.slot_values", v.len());
            slot_key(&mut t.sample, b, if d { 64 } else { pn }, k);
            frame.slot(m, v, f & 64 != 0);
        } else {
            assert_eq!(tag, 1);
            add(m, "count.accounts", 1);
            add(m, "bytes.acct_dir", 4);
            add(m, "bytes.acct_keys", kl);
            let (nonce, bal, roots, code) = (
                v[1] as usize,
                v[2] as usize,
                32 * (v[0] & 1) as usize,
                32 * ((v[0] >> 1) & 1) as usize,
            );
            assert_eq!(v.len(), 3 + nonce + bal + roots + code);
            add(m, "bytes.acct_flags", 3);
            add(m, "bytes.nonce", nonce);
            add(m, "bytes.balance", bal);
            add(m, "bytes.storage_root", roots);
            add(m, "bytes.code_hash", code);
            if code > 0 {
                *t.codes
                    .entry(v[v.len() - 32..].try_into().unwrap())
                    .or_default() += 1
            }
        }
    }
    assert_eq!(end, hi)
}
fn main() {
    let a: Vec<_> = std::env::args().collect();
    let f = File::open(&a[1]).unwrap();
    let areas = classify(&f);
    eprintln!("Reachability complete");
    let next = AtomicUsize::new(0);
    let mut all = Stats::default();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..a[2].parse::<usize>().unwrap())
            .map(|_| {
                s.spawn(|| {
                    let mut t = Stats::default();
                    let mut buf = vec![0; 2048 * P];
                    loop {
                        let p = next.fetch_add(2048, Relaxed);
                        if p >= areas.len() {
                            return t;
                        }
                        let n = 2048.min(areas.len() - p);
                        let b = &mut buf[..n * P];
                        f.read_exact_at(b, (p * P) as u64).unwrap();
                        let mut frame = Frame::default();
                        for (i, g) in b.chunks_exact(P).enumerate() {
                            page(g, &mut t, areas[p + i] as usize, &mut frame)
                        }
                        frame.finish(&mut t.sums[4]);
                        t.decode.append(&mut frame.decode);
                    }
                })
            })
            .collect();
        for h in workers {
            let t = h.join().unwrap();
            all.decode.extend(t.decode);
            for (m, part) in all.sums.iter_mut().zip(t.sums) {
                for (k, v) in part {
                    add(m, k, v)
                }
            }
            for (k, n) in t.codes {
                *all.codes.entry(k).or_default() += n
            }
            all.sample.extend(t.sample);
        }
    });
    for (i, m) in all.sums.iter().enumerate().skip(1) {
        let mut rows: Vec<_> = m.iter().collect();
        rows.sort();
        let total: usize = rows
            .iter()
            .filter(|(k, _)| k.starts_with("bytes."))
            .map(|(_, v)| **v)
            .sum();
        assert_eq!(
            total,
            areas.iter().filter(|&&x| x as usize == i).count() * P
        );
        for (k, v) in rows {
            println!("{i}\t{k}\t{v}")
        }
        println!("{i}\ttotal\t{total}")
    }
    let mut freq: Vec<_> = all.codes.into_values().collect();
    freq.sort_unstable_by(|a, b| b.cmp(a));
    println!("code\tdistinct\t{}", freq.len());
    assert!(freq.len() < 1 << 24);
    let mut refs = Vec::new();
    for (i, n) in freq.iter().enumerate() {
        let id = (i as u32).to_le_bytes();
        let bytes = if i < 255 {
            &id[..1]
        } else {
            &[255, id[0], id[1], id[2]][..]
        };
        let check = if bytes[0] < 255 {
            bytes[0] as usize
        } else {
            u32::from_le_bytes([bytes[1], bytes[2], bytes[3], 0]) as usize
        };
        assert_eq!(i, check);
        refs.push(bytes.len() * n)
    }
    println!("code\tencoded\t{}", refs.iter().sum::<usize>());
    all.decode.sort_unstable();
    let n = all.decode.len();
    println!(
        "values\tp50_ns\t{}\nvalues\tp99_ns\t{}",
        all.decode[n / 2],
        all.decode[n * 99 / 100]
    );
    all.sample.sort_unstable();
    println!("sample\trows\t{}", all.sample.len());
    for min in [2, 3, 4, 8, 16, 64] {
        let (mut d, mut hits) = (0, 0);
        for group in all.sample.chunk_by(|a, b| a == b) {
            if group.len() >= min {
                d += 1;
                hits += group.len()
            }
        }
        println!("sample\tmin{min}_keys\t{d}\nsample\tmin{min}_hits\t{hits}")
    }
}
