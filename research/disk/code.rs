// Measure a whole cold code slab with a bounded decompression unit.
// Order using a content sketch only. Equality and addressing never depend on it.
mod codec;
const LIMIT: usize = 65536;
fn sketch(code: &[u8]) -> u64 {
    let mut min = u64::MAX;
    for b in code.windows(8) {
        let w = u64::from_le_bytes(b.try_into().unwrap());
        if w != 0 {
            let x = w.wrapping_mul(0x9e3779b97f4a7c15);
            min = min.min((x ^ (x >> 29)).wrapping_mul(0xd6e8feb86659fd93));
        }
    }
    min
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let threads: usize = args[2].parse().unwrap();
    let b = std::fs::read(&args[1]).unwrap();
    assert_eq!(&b[..8], b"EDBCODE1");
    let mut rows = vec![];
    let mut pos = 64;
    while pos < b.len() {
        let n = u32::from_le_bytes(b[pos + 32..pos + 36].try_into().unwrap()) as usize;
        assert!(n <= LIMIT);
        rows.push((0u64, n, pos + 40));
        pos += 40 + n;
    }
    assert_eq!(pos, b.len());
    let stride = rows.len().div_ceil(threads);
    std::thread::scope(|s| {
        for part in rows.chunks_mut(stride) {
            let b = &b;
            s.spawn(move || {
                for (hash, n, p) in part {
                    *hash = sketch(&b[*p..*p + *n]);
                }
            });
        }
    });
    for order in ["original", "clustered"] {
        if order == "clustered" {
            rows.sort_unstable()
        }
        let mut results = std::thread::scope(|s| {
            let workers: Vec<_> = rows
                .chunks(stride)
                .map(|part| {
                    let b = &b;
                    s.spawn(move || {
                        let mut buf = Vec::with_capacity(LIMIT);
                        let mut stats = vec![];
                        for &(_, n, p) in part {
                            if buf.len() + n > LIMIT {
                                stats.push(codec::roundtrip(&buf));
                                buf.clear()
                            }
                            buf.extend_from_slice(&b[p..p + n]);
                        }
                        if !buf.is_empty() {
                            stats.push(codec::roundtrip(&buf))
                        }
                        stats
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        results.sort_unstable_by_key(|x| x.1);
        let compressed: usize = results.iter().map(|x| x.0).sum();
        let frames = results.len();
        // Charge 44 B/contract (full hash, frame id, offset, length, record CRC),
        // 24 B/frame (offset, sizes, checksum, flags) plus file header.
        let stored = compressed + 44 * rows.len() + 24 * frames + 64;
        println!(
            "{order}\t{}\t{frames}\t{compressed}\t{stored}\t{}\t{}",
            rows.len(),
            results[frames / 2].1,
            results[frames * 99 / 100].1
        );
    }
}
