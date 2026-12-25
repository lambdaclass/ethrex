use crate::v2::V2Pool;

/// `V2Pool::quote` is `floor(997 a y / (1000 x + 997 a))` for all inputs and reserves below 512,
/// tried one by one. All of them take the 128-bit path.
#[test]
fn v2_quote_of_small_numbers() {
    for x in 1..512u64 {
        for y in 1..512u64 {
            let pool = V2Pool {
                reserve0: x.into(),
                reserve1: y.into(),
            };
            for a in 1..512u64 {
                let (num, den) = (997 * a * y, 1000 * x + 997 * a);
                let out = pool.quote(a.into(), true).unwrap() as u64;
                assert!(out * den <= num && num < (out + 1) * den, "{a} {x} {y}: {out}");
            }
        }
    }
}
