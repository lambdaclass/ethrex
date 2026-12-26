use crate::v2::V2Pool;

/// `V2Pool::quote` is `floor(keep a y / (10000 x + keep a))` for all inputs and reserves below 512
/// and the fees of Uniswap and PancakeSwap, tried one by one, and `None` where that is 0. All take the 128-bit path.
pub fn v2_quote_of_small_numbers() {
    for (keep, x) in [9_970, 9_975].into_iter().flat_map(|k| (1..512u64).map(move |x| (k, x))) {
        for y in 1..512u64 {
            let pool = V2Pool {
                keep,
                ..V2Pool::new(x.into(), y.into())
            };
            let keep = u64::from(keep);
            for a in 1..512u64 {
                let (num, den) = (keep * a * y, 10_000 * x + keep * a);
                let out = pool.quote(a.into(), true).map_or(0, |out| {
                    assert!(out > 0);
                    out as u64
                });
                assert!(
                    out * den <= num && num < (out + 1) * den,
                    "{a} {x} {y}: {out}"
                );
            }
        }
    }
}
