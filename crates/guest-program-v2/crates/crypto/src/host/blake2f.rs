//! BLAKE2b's compression function F with a caller-chosen round count, from the spec's
//! `crypto/blake2.py` (`Blake2.compress` with `Blake2b`'s parameters). None of the host-only
//! crates exposes F with a custom round count.

const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

const IV: [u64; 8] = [
    0x6A09E667F3BCC908,
    0xBB67AE8584CAA73B,
    0x3C6EF372FE94F82B,
    0xA54FF53A5F1D36F1,
    0x510E527FADE682D1,
    0x9B05688C2B3E6C1F,
    0x1F83D9ABFB41BD6B,
    0x5BE0CD19137E2179,
];

const MIX: [[usize; 4]; 8] = [
    [0, 4, 8, 12],
    [1, 5, 9, 13],
    [2, 6, 10, 14],
    [3, 7, 11, 15],
    [0, 5, 10, 15],
    [1, 6, 11, 12],
    [2, 7, 8, 13],
    [3, 4, 9, 14],
];

fn g(v: &mut [u64; 16], [a, b, c, d]: [usize; 4], x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

pub fn compress(rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&IV);
    v[12] ^= t[0];
    v[13] ^= t[1];
    if last {
        v[14] = !v[14];
    }
    // Past ten rounds the message schedule wraps around.
    for index in 0..rounds as usize {
        round(&mut v, m, index % SIGMA.len());
    }
    for (index, word) in h.iter_mut().enumerate() {
        *word ^= v[index] ^ v[index + 8];
    }
}

/// One round with the message permutation `SIGMA[index]`, `index` below 10: what ZisK's
/// `blake2b_round` syscall computes.
pub(crate) fn round(v: &mut [u64; 16], m: &[u64; 16], index: usize) {
    let s = &SIGMA[index];
    for (column, mix) in MIX.iter().enumerate() {
        g(v, *mix, m[s[2 * column]], m[s[2 * column + 1]]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7693 Appendix A: BLAKE2b-512("abc"), one 12-round compression of the final block
    /// from the parameter-block state (digest length 64, fanout 1, depth 1).
    #[test]
    fn rfc7693_abc() {
        let mut h = IV;
        h[0] ^= 0x0101_0040;
        let mut m = [0u64; 16];
        m[0] = 0x0063_6261;
        compress(12, &mut h, &m, &[3, 0], true);
        let digest: Vec<u8> = h.iter().flat_map(|word| word.to_le_bytes()).collect();
        assert_eq!(
            primitives::hex::encode(&digest),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d1\
             7d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
    }

    #[test]
    fn zero_rounds_only_fold_the_state() {
        // With no rounds v is h ‖ IV with the counter and flag folded in, so h' = h ^ h ^ v[8..].
        let mut h = [1, 2, 3, 4, 5, 6, 7, 8];
        compress(0, &mut h, &[0; 16], &[5, 6], true);
        let mut expected = IV;
        expected[4] ^= 5;
        expected[5] ^= 6;
        expected[6] = !expected[6];
        assert_eq!(h, expected);
    }
}
