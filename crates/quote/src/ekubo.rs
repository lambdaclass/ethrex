//! Ekubo V2 and V3 on Ethereum: liquidity in ranges, as in Uniswap V3, with other numbers.
//!
//! Prices have 128 binary digits after the point and are kept as a float of 94, ticks are a
//! hundred times finer, and fees are parts of 2^64. All of it was worked out from what the
//! deployed contract does: the events of its swaps, its storage and its answers.

use crate::{
    math::{div_up, mul_div, mul_div_up, mul_shift},
    v3::{Ranged, RangedState, Rules, Ticks},
};
use ruint::aliases::U256;
use std::sync::Arc;

pub const MAX_TICK: i32 = 88_722_835;
/// Binary digits that a price keeps.
const KEPT: usize = 94;

/// `2^128 / 1.000001^(2^i / 2)`.
const INV_SQRT_POWERS: [u128; 27] = [
    0xfffff79c8499329c7cbb2510d893283b,
    0xffffef390978c398134b4ff3764fe410,
    0xffffde72140b00a354bd3dc828e976c9,
    0xffffbce42c7be6c998ad6318193c0b18,
    0xffff79c86a8f6150a32d9778eceef97c,
    0xfffef3911b7cff24ba1b3dbb5f8f5974,
    0xfffde72350725cc4ea8feece3b5f13c8,
    0xfffbce4b06c196e9247ac87695d53c60,
    0xfff79ca7a4d1bf1ee8556cea23cdbaa5,
    0xffef3995a5b6a6267530f207142a5764,
    0xffde7444b28145508125d10077ba83b8,
    0xffbceceeb791747f10df216f2e53ec57,
    0xff79eb706b9a64c6431d76e63531e929,
    0xfef41d1a5f2ae3a20676bec6f7f9459a,
    0xfde95287d26d81bea159c37073122c73,
    0xfbd701c7cbc4c8a6bb81efd232d1e4e7,
    0xf7bf5211c72f5185f372aeb1d48f937e,
    0xefc2bf59df33ecc28125cf78ec4f167f,
    0xe08d35706200796273f0b3a981d90cfd,
    0xc4f76b68947482dc198a48a54348c4ed,
    0x978bcb9894317807e5fa4498eee7c0fa,
    0x59b63684b86e9f486ec54727371ba6ca,
    0x1f703399d88f6aa83a28b22d4a1f56e3,
    0x3dc5dac7376e20fc8679758d1bcdcfc,
    0xee7e32d61fdb0a5e622b820f681d0,
    0xde2ee4bc381afa7089aa84bb66,
    0xc0d55d4d7152c25fb139,
];

/// The rules of Ekubo V2 and V3.
#[derive(Clone, Copy, Debug)]
pub struct Ekubo;

pub type EkuboPool = Ranged<Ekubo>;
pub type EkuboState = RangedState<Ekubo>;

impl EkuboState {
    /// A pool that spreads its liquidity over all prices.
    pub fn over_all(sqrt_price: U256, tick: i32, liquidity: u128, fee: u64) -> Option<Self> {
        let all = i128::try_from(liquidity).ok()?;
        Some(Self {
            sqrt_price,
            tick,
            liquidity,
            fees: [fee; 2],
            ticks: Arc::new(Ticks {
                spacing: MAX_TICK,
                lo: -MAX_TICK,
                hi: MAX_TICK,
                list: vec![(-MAX_TICK, all), (MAX_TICK, -all)],
            }),
        })
    }
}

/// A price as the contract stores it: two bits that say how far to shift the others.
pub fn unpack_price(float: u128) -> U256 {
    let shift = 2 + 32 * (float >> KEPT) as usize;
    U256::from(float & ((1 << KEPT) - 1)) << shift
}

/// Rounds a price to what the contract can store. `None` if it is too large.
fn rounded(price: U256, up: bool) -> Option<U256> {
    let cut = |shift: usize| -> U256 { price >> shift };
    let shift = [2, 34, 66, 98]
        .into_iter()
        .find(|shift| cut(*shift).bit_len() <= KEPT)?;
    let down: U256 = cut(shift) << shift;
    if up && down != price {
        // One more can need another digit. It is a power of two then, which any shift can hold.
        return down.checked_add(U256::ONE << shift);
    }
    Some(down)
}

/// The square-root price at a tick, rounded as the contract does.
pub fn sqrt_price_at_tick(tick: i32) -> Option<U256> {
    if tick.unsigned_abs() > MAX_TICK.unsigned_abs() {
        return None;
    }
    let mut ratio = U256::ONE << 128;
    for (i, power) in INV_SQRT_POWERS.iter().enumerate() {
        if tick.unsigned_abs() >> i & 1 == 1 {
            ratio = (ratio * U256::from(*power)) >> 128;
        }
    }
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    rounded(ratio, false)
}

/// Token0 between two prices, `lo <= hi`.
fn amount0(lo: U256, hi: U256, liquidity: u128, up: bool) -> Option<U256> {
    let scaled = U256::from(liquidity) << 128;
    let apart = hi.checked_sub(lo)?;
    if up {
        div_up(mul_div_up(scaled, apart, hi)?, lo)
    } else {
        mul_div(scaled, apart, hi)?.0.checked_div(lo)
    }
}

/// Token1 between two prices, `lo <= hi`.
fn amount1(lo: U256, hi: U256, liquidity: u128, up: bool) -> Option<U256> {
    let (whole, rest) = mul_shift(U256::from(liquidity), hi.checked_sub(lo)?, 128)?;
    whole.checked_add(U256::from(rest && up))
}

impl Rules for Ekubo {
    type Fee = u64;
    const DIGITS: i32 = 128;
    const BIAS: i32 = 89_421_695;
    const ROUNDS_BACK: bool = true;
    const MOST: u128 = i128::MAX as u128;

    /// The contract takes any fee. Nobody trades at more than half.
    fn sane(fee: u64) -> bool {
        fee <= 1 << 63
    }

    fn keep(fee: u64) -> f64 {
        1.0 - fee as f64 / 2f64.powi(64)
    }

    fn price_at(tick: i32) -> Option<U256> {
        sqrt_price_at_tick(tick)
    }

    fn tick_at(price: U256) -> i32 {
        let (mut low, mut high) = (-MAX_TICK, MAX_TICK);
        while low < high {
            let middle = low + (high - low + 1) / 2;
            if sqrt_price_at_tick(middle).is_some_and(|at| at <= price) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        low
    }

    fn full_step(
        price: U256,
        end: U256,
        liquidity: u128,
        fee: u64,
        down: bool,
    ) -> Option<(u128, u128)> {
        let (input, output) = if down {
            (
                amount0(end, price, liquidity, true)?,
                amount1(end, price, liquidity, false)?,
            )
        } else {
            (
                amount1(price, end, liquidity, true)?,
                amount0(price, end, liquidity, false)?,
            )
        };
        let one = U256::ONE << 64;
        let input = mul_div_up(input, one, one - U256::from(fee))?;
        // A step that takes more than the contract can count is never completed: pools over all
        // prices end in one each way.
        let end = (Self::MOST + 1, 0);
        let count = |n: U256| u128::try_from(n).ok().filter(|n| *n <= Self::MOST);
        Some(count(input).zip(count(output)).unwrap_or(end))
    }

    fn absorbed(stop: U256, liquidity: u128, fee: u64, down: bool) -> u128 {
        // One in the last place of the price just past the stop, or a little more.
        let place = [2, 34, 66, 98].into_iter().find(|place| {
            let high: U256 = stop >> *place;
            high.bit_len() < KEPT
        });
        let place = 2f64.powi(place.unwrap_or(98));
        let (stop, one) = (f64::from(stop), 2f64.powi(128));
        let input = if down {
            one / stop * (place / stop)
        } else {
            place / one
        };
        (input * liquidity as f64 / Self::keep(fee) * 1.01) as u128 + 8
    }

    fn partial_step(
        price: U256,
        liquidity: u128,
        left: u128,
        fee: u64,
        down: bool,
    ) -> Option<(u128, U256)> {
        let paid: U256 = (U256::from(left) * U256::from(fee) + U256::from(u64::MAX)) >> 64;
        let input = U256::from(left).checked_sub(paid)?;
        if input.is_zero() {
            return Some((0, price));
        }
        let (output, next) = if down {
            let scaled = U256::from(liquidity) << 128;
            let next = div_up(scaled, scaled.checked_div(price)?.checked_add(input)?)?;
            let next = rounded(next, true)?.min(price);
            (amount1(next, price, liquidity, false)?, next)
        } else {
            let input: U256 = input << 128;
            let more = input.checked_div(U256::from(liquidity))?;
            let next = rounded(price.checked_add(more)?, false)?.max(price);
            (amount0(price, next, liquidity, false)?, next)
        };
        Some((u128::try_from(output).ok()?, next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn hex(value: &Value) -> u128 {
        u128::from_str_radix(value.as_str().unwrap(), 16).unwrap()
    }

    /// Swaps of real pools that ended before any tick that changes the liquidity.
    #[test]
    fn quotes_equal_mainnet_swaps() {
        let text = include_str!("../../../tooling/fork/testdata/ekubo-swaps.json");
        let data: Value = serde_json::from_str(text).unwrap();
        let mut count = 0;
        for swap in data["swaps"].as_array().unwrap() {
            let pool = &data["pools"][swap[0].as_u64().unwrap() as usize];
            let fee = hex(&pool["fee"]) as u64;
            let spacing = pool["spacing"].as_i64().unwrap() as i32;
            let (before, tick) = (
                unpack_price(hex(&swap[1])),
                swap[2].as_i64().unwrap() as i32,
            );
            let liquidity = hex(&swap[3]);
            let state = if spacing == 0 {
                EkuboState::over_all(before, tick, liquidity, fee).unwrap()
            } else {
                let far = 600 * spacing;
                EkuboState {
                    sqrt_price: before,
                    tick,
                    liquidity,
                    fees: [fee; 2],
                    ticks: Arc::new(Ticks {
                        spacing,
                        lo: (tick - far).max(-MAX_TICK),
                        hi: (tick + far).min(MAX_TICK),
                        list: vec![],
                    }),
                }
            };
            let pool = EkuboPool::new(&state).unwrap();
            let zero_for_one = swap[4].as_bool().unwrap();
            let (amount, out) = (hex(&swap[5]), hex(&swap[6]));
            let (got, after) = pool.swap(amount, zero_for_one).unwrap();
            assert_eq!(got, out, "{swap}");
            assert_eq!(after.sqrt_price(), unpack_price(hex(&swap[7])), "{swap}");
            assert_eq!(after.tick(), swap[8].as_i64().unwrap() as i32, "{swap}");
            assert_eq!(pool.quote(amount, zero_for_one), Some(out));
            count += 1;
        }
        assert!(count > 300, "{count}");
        for tick in data["ticks"].as_array().unwrap() {
            let at = tick[0].as_i64().unwrap() as i32;
            let price = unpack_price(hex(&tick[1]));
            assert_eq!(sqrt_price_at_tick(at), Some(price), "{at}");
            assert_eq!(Ekubo::tick_at(price), at);
        }
    }

    /// Close to stops the contract rounds a price back onto them, and what is left is gone. Most of
    /// all where a price of just over a power of two leaves few digits after the point.
    #[test]
    fn quotes_equal_the_walk_of_the_contract() {
        let mut seed = 5u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut near = 0;
        for round in 0..400 {
            let spacing = [1, 50, 200, 4_988][random(4) as usize];
            let middle = [28_600, 0, -20_256_000, 44_361_000][random(4) as usize];
            let middle = middle / spacing * spacing;
            let mut net: std::collections::BTreeMap<i32, i128> = Default::default();
            let mut liquidity = 0;
            for _ in 0..1 + random(6) {
                let size = 1i128 << (8 + random(82));
                let from = middle + (random(60) as i32 - 40) * spacing;
                let to = from + (1 + random(50) as i32) * spacing;
                *net.entry(from).or_default() += size;
                *net.entry(to).or_default() -= size;
                if (from..to).contains(&middle) {
                    liquidity += size as u128;
                }
            }
            net.retain(|_, net| *net != 0);
            let state = EkuboState {
                sqrt_price: sqrt_price_at_tick(middle).unwrap(),
                tick: middle,
                liquidity,
                fees: [[0, 1 << 44, 1 << 57][random(3) as usize]; 2],
                ticks: Arc::new(Ticks {
                    spacing,
                    lo: middle - 400 * spacing,
                    hi: middle + 400 * spacing,
                    list: net.into_iter().collect(),
                }),
            };
            let mut pool = EkuboPool::new(&state).unwrap();
            for turn in 0..3 {
                for side in [true, false] {
                    let most = pool.max_in(side);
                    let mut amounts: Vec<u128> = (0..90).map(|i| 1u128 << i).collect();
                    for stop in pool.stop_costs(side) {
                        amounts.extend((stop.saturating_sub(3)..stop.saturating_add(9)).chain(
                            (3..70).map(|i| stop.saturating_add(random(1 << 20).into()) + (1 << i)),
                        ));
                    }
                    for amount in amounts.into_iter().filter(|a| *a > 0 && *a <= most) {
                        let quote = pool.quote(amount, side);
                        let walk = pool.quote_by_walking(amount, side);
                        assert_eq!(quote, walk, "{round} {turn} {side} {amount} {state:?}");
                        near += 1;
                    }
                }
                // On from wherever a swap ends, on a stop now and then.
                let side = random(2) == 0;
                let stops = pool.stop_costs(side);
                let most = pool.max_in(side);
                let amount = match stops.first() {
                    Some(stop) if random(2) == 0 => (*stop).min(most),
                    _ => most / u128::from(2 + random(1_000)),
                };
                if let Some((_, after)) = pool.swap(amount, side) {
                    pool = after;
                }
            }
        }
        assert!(near > 100_000, "{near}");
    }

    #[test]
    fn ticks_without_a_price_have_none() {
        assert!(sqrt_price_at_tick(MAX_TICK).is_some() && sqrt_price_at_tick(-MAX_TICK).is_some());
        for tick in [
            MAX_TICK + 1,
            -MAX_TICK - 1,
            i32::MAX,
            i32::MIN,
            i32::MIN + 1,
        ] {
            assert_eq!(sqrt_price_at_tick(tick), None, "{tick}");
        }
        // Nor is there a pool there, whatever a message says.
        let state = EkuboState::over_all(U256::ONE << 128, 0, 1 << 40, 0).unwrap();
        assert!(EkuboPool::new(&state).is_some());
        for (lo, hi) in [
            (i32::MIN, MAX_TICK),
            (-MAX_TICK, i32::MAX),
            (i32::MIN, i32::MAX),
        ] {
            let ticks = Ticks {
                spacing: 1,
                lo,
                hi,
                list: vec![(i32::MIN, 1), (i32::MAX, -1)],
            };
            let ticks = Arc::new(ticks);
            assert!(
                EkuboPool::new(&EkuboState {
                    ticks,
                    ..state.clone()
                })
                .is_none()
            );
        }
    }

    #[test]
    fn prices_round_to_what_can_be_stored() {
        let one = U256::ONE << 128;
        assert_eq!(rounded(one, true), Some(one));
        assert_eq!(rounded(one + U256::ONE, false), Some(one));
        assert_eq!(
            rounded(one + U256::ONE, true),
            Some(one + (U256::ONE << 66))
        );
        assert_eq!(rounded(U256::MAX, false), None);
        let full: U256 = (U256::ONE << 96) - U256::ONE;
        assert_eq!(rounded(full, true), Some(U256::ONE << 96));
    }
}
