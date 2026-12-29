//! Questions about one pool from the other side: not what an amount gives, but how much can go in
//! before the price is no longer good enough.
//!
//! Prices are units of the token bought for each unit of the token sold, after the fee, in the
//! smallest units of both.

use crate::{AnyPool, math::float_below, route::Near, v2::MAX_RESERVE};
use ruint::aliases::U256;

/// Tries at closing in on a price in floating point. It takes about eight.
const TRIES: usize = 64;
/// Steps down to an amount whose output, a whole number, is worth it.
const SETTLE: usize = 6;
/// Below this output, one unit of it is a part of the price that counts.
const COARSE: u128 = 1 << 32;
/// Close enough to go on with whole numbers.
const CLOSE: f64 = 1e-13;

impl AnyPool<'_> {
    /// The price of the smallest trade. Zero if the pool cannot trade that way.
    pub fn price(&self, zero_for_one: bool) -> f64 {
        if self.is_empty() {
            return 0.0;
        }
        self.rate(zero_for_one)
    }

    /// An estimate of the largest input it can quote, or zero if it finds none. A little more can fit.
    /// For Fluid pools it is searched for to about a millionth.
    pub fn max_in(&self, zero_for_one: bool) -> u128 {
        match self {
            Self::V3(pool) => pool.max_in(zero_for_one),
            Self::Ekubo(pool) => pool.max_in(zero_for_one),
            Self::Fluid(pool) => pool.max_in(zero_for_one),
            Self::Sampled(pool) => pool.max_in(zero_for_one),
            // These have no end but that of their numbers, or of what is there to be paid.
            Self::V2(_) | Self::Stable { .. } => {
                let fits = |amount: u128| self.quote(amount, zero_for_one).is_some();
                if let Self::V2(pool) = self {
                    let has = [pool.reserve1, pool.reserve0][usize::from(zero_for_one)];
                    let most = MAX_RESERVE.saturating_sub(has);
                    if fits(most) {
                        return most;
                    }
                }
                let Some(top) = (0..128).rev().map(|bit| 1 << bit).find(|top| fits(*top)) else {
                    return 0;
                };
                last(top, top.saturating_mul(2), fits)
            }
        }
    }

    /// Looks for a large trade that gets at least `price.0` for every `price.1` put in, as input and
    /// output. What it returns does get that, and is what [`Self::quote`] says.
    ///
    /// It is a search, without a promise to find the largest such trade, or any: more can be good
    /// too, and `None` does not prove that there is none. It starts from floating point and takes the
    /// average price to fall as trades grow. So it can miss
    /// - trades that beat the price by little, where rounding makes amounts next to each other good
    ///   and bad by turns, or where the two prices are the same in floating point
    /// - trades of any worth in a pool whose price gets better with size, as samples can have it.
    ///
    /// A caller that must not miss a trade has to try amounts itself.
    pub fn trade_at_price(&self, price: (u128, u128), zero_for_one: bool) -> Option<(u128, u128)> {
        let fair = |amount: u128, out: u128| {
            U256::from(out) * U256::from(price.1) >= U256::from(amount) * U256::from(price.0)
        };
        let good = |amount: u128| {
            let out = self.quote(amount, zero_for_one);
            out.is_some_and(|out| fair(amount, out))
        };
        if price.0 == 0 {
            let most = self.max_in(zero_for_one);
            return Some((most, self.quote(most, zero_for_one)?));
        }
        let limit = price.0 as f64 / price.1 as f64;
        if self.price(zero_for_one) <= limit {
            return None;
        }
        // More than the pool can quote is not good either, so its end needs no looking for.
        let guess = (self.near(limit, zero_for_one) as u128).max(1);
        let step = |i: u32| (guess >> 45).max(1).saturating_mul(1 << i.min(100));
        // The most that can go in for what an amount gives. An amount is good if that is no less, and
        // no good amount below it is more than that either. So going down from one such amount to
        // the next misses none.
        let worth = |amount: u128| {
            let out = self.quote(amount, zero_for_one)?;
            let most = U256::from(out) * U256::from(price.1) / U256::from(price.0);
            Some(u128::try_from(most).unwrap_or(u128::MAX))
        };
        let settle = |mut amount: u128| {
            for _ in 0..SETTLE {
                let most = worth(amount)?;
                if most >= amount || most == 0 {
                    return (most >= amount).then_some(amount);
                }
                amount = most;
            }
            None
        };
        // Up from a good amount until one is not.
        let climb = |from: u128| {
            let (mut low, mut high) = (from, from);
            for i in 0..128 {
                high = from.saturating_add(step(i));
                if !good(high) {
                    break;
                }
                low = high;
            }
            last(low, high, good)
        };
        let first = self.quote(guess, zero_for_one);
        let coarse = first.is_some_and(|out| out < COARSE);
        let amount = if first.is_some_and(|out| fair(guess, out)) {
            climb(guess)
        } else if let Some(settled) = coarse.then(|| settle(guess)).flatten() {
            // Rounding spoils most amounts around here, so a plain search could miss the good ones.
            climb(settled)
        } else {
            let (mut low, mut high) = (guess, guess);
            let below = (0..128).map_while(|i| guess.checked_sub(step(i)));
            // About halfway a trade beats the price by the most. The last is nothing, which is no
            // trade. Each is below the one before, or `high` could end up below `low`.
            let half = guess / 2;
            let above = below.clone().take_while(|amount| *amount > half);
            let rest = below.skip_while(|amount| *amount >= half);
            for amount in above.chain([half]).chain(rest).chain([0]) {
                low = amount;
                if amount == 0 || good(amount) {
                    break;
                }
                high = amount;
            }
            last(low, high, good)
        };
        if amount == 0 {
            return None;
        }
        Some((amount, self.quote(amount, zero_for_one)?))
    }

    /// The trade whose last unit gets `price`, as input and output: past it, selling at that price
    /// elsewhere is better. It stops where the pool ends if that comes first. `None` if the price
    /// is that low already.
    ///
    /// The next trade starts at that price where fees are set aside, as in V3 pools. Where they
    /// stay in the pool, as in V2 pools, it starts a little lower.
    ///
    /// Floating point finds it, so the price is that one to about nine digits.
    pub fn trade_down_to(&self, price: f64, zero_for_one: bool) -> Option<(u128, u128)> {
        if !(price > 0.0 && price < self.price(zero_for_one)) {
            return None;
        }
        let trade = self.trade_to(price, zero_for_one, &Near::default());
        let amount = trade.input as u128;
        if let Some(out) = self.quote(amount, zero_for_one) {
            return Some((amount, out));
        }
        let amount = amount.min(self.max_in(zero_for_one));
        Some((amount, self.quote(amount, zero_for_one)?))
    }

    /// About the input whose average price is `limit`, which is below the price now.
    fn near(&self, limit: f64, zero_for_one: bool) -> f64 {
        let near = Near::default();
        // The last unit of that trade gets less than the average: how much less is looked for.
        // Both ends are logarithms of its rate and how far the average is above the limit there.
        let at = |rate: f64| {
            let trade = self.trade_to(rate.exp(), zero_for_one, &near);
            (trade.input, (trade.output / trade.input / limit).ln())
        };
        let mut high = limit.ln();
        let mut low = high - (self.price(zero_for_one) / limit).ln().max(1e-12);
        let (mut input, mut under) = at(low);
        while under > 0.0 && low > high - 200.0 {
            low = 3.0f64.mul_add(low - high, high);
            (input, under) = at(low);
        }
        let (_, mut over) = at(high);
        for _ in 0..TRIES {
            if !(over > 0.0 && under < 0.0) || over - under < CLOSE {
                break;
            }
            let middle = (over * low - under * high) / (over - under);
            let (tried, off) = at(middle);
            input = tried;
            if off.abs() < CLOSE {
                break;
            }
            // Halving the end that stays keeps both of them moving.
            if off > 0.0 {
                (high, over, under) = (middle, off, under / 2.0);
            } else {
                (low, under, over) = (middle, off, over / 2.0);
            }
        }
        float_below(input as u128)
    }
}

/// From a good amount and a bad one above it, a good amount with a bad one right above. If all above
/// the first bad one are bad too, it is the largest good one. The same amount twice is returned.
fn last(mut good: u128, mut bad: u128, is_good: impl Fn(u128) -> bool) -> u128 {
    while bad - good > 1 {
        let middle = good + (bad - good) / 2;
        if is_good(middle) {
            good = middle;
        } else {
            bad = middle;
        }
    }
    good
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SampledPool, StablePool, V2Pool, V3Pool,
        math::sqrt_price_at_tick,
        stable::StableState,
        v3::{Ticks, V3State},
    };
    use std::sync::Arc;

    const E18: u128 = 10u128.pow(18);

    fn v3() -> V3Pool {
        let list = vec![
            (-6_000, 4 * E18 as i128),
            (-600, 90 * E18 as i128),
            (-60, 900 * E18 as i128),
            (60, -900 * E18 as i128),
            (1_200, -90 * E18 as i128),
            (6_000, -4 * E18 as i128),
        ];
        V3Pool::new(&V3State {
            sqrt_price: sqrt_price_at_tick(7).unwrap() + U256::from(12_345),
            tick: 7,
            liquidity: 994 * E18,
            fees: [500; 2],
            ticks: Arc::new(Ticks {
                spacing: 60,
                lo: -7_000,
                hi: 7_000,
                list,
            }),
        })
        .unwrap()
    }

    fn stable() -> StablePool {
        StablePool::new(StableState {
            balances: vec![30_000_000 * E18, 25_000_000 * 1_000_000],
            rates: [18, 30].map(|n| U256::from(10u128.pow(n))).to_vec(),
            amp: 40_000,
            fee: 4_000_000,
            offpeg: 20_000_000_000,
            admin_fee: 5_000_000_000,
            legacy: false,
        })
        .unwrap()
    }

    fn each(mut test: impl FnMut(&str, AnyPool, bool)) {
        let v2 = V2Pool::new(3_000 * E18, 9_000_000 * 1_000_000);
        let short = V2Pool {
            most: [100 * E18, 10_000 * 1_000_000],
            ..v2
        };
        let (v3, stable) = (v3(), stable());
        let curve = |n: u128| (1..60).map(|i| (i * n, i * n - i * i * n / 200)).collect();
        let sampled = SampledPool::new([curve(E18), curve(1_000_000)]).unwrap();
        for zero_for_one in [true, false] {
            test("v2", AnyPool::V2(&v2), zero_for_one);
            test("v2 that lacks tokens", AnyPool::V2(&short), zero_for_one);
            test("v3", AnyPool::V3(&v3), zero_for_one);
            test("sampled", AnyPool::Sampled(&sampled), zero_for_one);
            let pool = AnyPool::Stable {
                pool: &stable,
                token0: 0,
                token1: 1,
            };
            test("stable", pool, zero_for_one);
        }
    }

    #[test]
    fn no_pool_takes_more_than_the_largest_input() {
        each(|name, pool, side| {
            let most = pool.max_in(side);
            assert!(pool.quote(most, side).is_some(), "{name} {side}");
            let more = most.checked_add(2).and_then(|more| pool.quote(more, side));
            assert_eq!(more, None, "{name} {side}");
        });
        let empty = V2Pool::new(0, 0);
        let empty = AnyPool::V2(&empty);
        assert_eq!((empty.max_in(true), empty.price(true)), (0, 0.0));
        assert_eq!(empty.trade_at_price((1, 1), true), None);
        assert_eq!(empty.trade_down_to(1.0, true), None);
        // One that takes nothing one way.
        let full = V2Pool::new(1, u128::MAX);
        assert_eq!(AnyPool::V2(&full).trade_at_price((0, 1), false), None);
    }

    /// Against trying every amount, on pools small enough for that.
    #[test]
    fn finds_what_beats_the_price_by_a_unit_in_small_pools() {
        let mut seed = 3u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut found = 0;
        for _ in 0..3_000 {
            let reserves = [0; 2].map(|_: u64| 1_000 + u128::from(random(3_000_000)));
            let pool = V2Pool::new(reserves[0], reserves[1]);
            let pool = AnyPool::V2(&pool);
            let limit = pool.price(true) * (1.0 - random(1_000) as f64 / 40_000.0);
            let price = ((limit * 1e9) as u128, 10u128.pow(9));
            let beats = |amount: u128, by: u128| {
                let out = pool.quote(amount, true);
                out.is_some_and(|out| {
                    (out - by.min(out)) * price.1 >= amount * price.0 && out >= by
                })
            };
            let largest = (1..reserves[0] / 20).rev().find(|amount| beats(*amount, 1));
            let answer = pool.trade_at_price(price, true);
            if let Some((input, output)) = answer {
                assert_eq!(pool.quote(input, true), Some(output));
                assert!(beats(input, 0), "{reserves:?} {price:?} {input}");
            }
            if let Some(largest) = largest {
                found += 1;
                let input = answer.map_or(0, |answer| answer.0);
                assert!(input >= largest, "{reserves:?} {price:?} {input} {largest}");
            }
        }
        assert!(found > 1_000, "{found}");
    }

    /// The same for V3 pools, where one unit of input can be worth many of output.
    #[test]
    fn finds_what_beats_the_price_by_a_unit_of_each_in_v3_pools_of_one_range() {
        let mut seed = 5u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut found = 0;
        for round in 0..1_500 {
            // Prices from a hundredth to a hundred.
            let tick = random(92_000) as i32 - 46_000;
            let liquidity = 1u128 << (20 + random(14));
            let range = [(tick - 6_000) / 60 * 60, (tick + 6_000) / 60 * 60];
            let pool = V3Pool::new(&V3State {
                sqrt_price: sqrt_price_at_tick(tick).unwrap(),
                tick,
                liquidity,
                fees: [3_000; 2],
                ticks: Arc::new(Ticks {
                    spacing: 60,
                    lo: range[0] - 15_360,
                    hi: range[1] + 15_360,
                    list: vec![
                        (range[0], liquidity as i128),
                        (range[1], -(liquidity as i128)),
                    ],
                }),
            })
            .unwrap();
            let (pool, side) = (AnyPool::V3(&pool), round % 2 == 0);
            let limit = pool.price(side) * (1.0 - (1 + random(800)) as f64 / 40_000.0);
            let price = ((limit * 1e9) as u128, 10u128.pow(9));
            // Units of output for one of each.
            let units = 2 + (pool.price(side) / 0.997) as u128;
            let beats = |amount: u128, by: u128| {
                let out = pool.quote(amount, side);
                out.is_some_and(|out| out >= by && (out - by) * price.1 >= amount * price.0)
            };
            let most = pool.max_in(side).min(40_000);
            let largest = (1..=most).rev().find(|amount| beats(*amount, units));
            let answer = pool.trade_at_price(price, side);
            if let Some((input, output)) = answer {
                assert_eq!(pool.quote(input, side), Some(output));
                assert!(beats(input, 0), "{tick} {liquidity} {price:?} {input}");
            }
            if let Some(largest) = largest {
                found += 1;
                let input = answer.map_or(0, |answer| answer.0);
                assert!(
                    input >= largest,
                    "{tick} {liquidity} {side} {price:?} {input} {largest}"
                );
            }
        }
        assert!(found > 700, "{found}");
    }

    /// Good trades that the search is known to miss, as its description says. If it finds one some
    /// day, all the better: then this has to change.
    #[test]
    fn misses_some_good_trades() {
        let missed = |pool: AnyPool, side, input: u128, price: (u128, u128)| {
            let out = pool.quote(input, side).unwrap();
            assert!(
                U256::from(out) * U256::from(price.1) > U256::from(input) * U256::from(price.0)
            );
            assert_eq!(pool.trade_at_price(price, side), None);
        };
        // The price gets better with size.
        let points = vec![(3, 2), (1_000_000, 999_999)];
        let sampled = SampledPool::new([points, vec![]]).unwrap();
        missed(AnyPool::Sampled(&sampled), true, 1_000_000, (9, 10));
        // A price at many ticks, where one unit put in is worth 61 million.
        let tick = -179_315;
        let v3 = V3Pool::new(&V3State {
            sqrt_price: sqrt_price_at_tick(tick).unwrap(),
            tick,
            liquidity: 134_217_728,
            fees: [100; 2],
            ticks: Arc::new(Ticks {
                spacing: 1,
                lo: -179_827,
                hi: -178_803,
                list: vec![
                    (-179_320, 134_217_728),
                    (-179_310, -117_440_512),
                    (-179_300, 34_342_961_152),
                    (-179_290, -34_351_349_760),
                    (-179_280, -4_194_304),
                    (-179_270, 68_715_282_432),
                    (-179_260, -68_719_476_736),
                ],
            }),
        })
        .unwrap();
        missed(AnyPool::V3(&v3), false, 2_202, (134_274_932_408, 2_202));
    }

    /// Close to the price of the smallest trade, only amounts that waste next to nothing of the
    /// last unit of output are good.
    #[test]
    fn finds_trades_between_those_that_rounding_spoils() {
        let pool = V2Pool::new(10u128.pow(24), 10u128.pow(12));
        let pool = AnyPool::V2(&pool);
        let price = (996_999, E18);
        let (input, output) = pool.trade_at_price(price, true).unwrap();
        assert_eq!(pool.quote(input, true), Some(output));
        assert!(
            U256::from(output) * U256::from(price.1) >= U256::from(input) * U256::from(price.0)
        );
        // What a search over all outputs finds is 1.006e18.
        assert!(input > E18 / 10 * 9, "{input}");
        // The same the other way, and for limits ever closer.
        for near in [1e-4, 1e-6, 3e-7] {
            for side in [true, false] {
                let limit = pool.price(side) * (1.0 - near);
                let price = ((limit * 1e24) as u128, 10u128.pow(24));
                let (input, output) = pool.trade_at_price(price, side).unwrap();
                assert!(
                    U256::from(output) * U256::from(price.1)
                        >= U256::from(input) * U256::from(price.0)
                );
            }
        }
    }

    /// So it is in these pools and at these prices, unless the pool ends there. It is no rule.
    #[test]
    fn one_unit_more_would_get_a_worse_price_here() {
        const UNIT: u128 = 10u128.pow(24);
        each(|name, pool, side| {
            let price = pool.price(side);
            for part in [0.999_999, 0.999, 0.99, 0.9, 0.5, 0.01] {
                let limit = ((price * part * UNIT as f64) as u128, UNIT);
                let good = |amount: u128, out: u128| {
                    U256::from(out) * U256::from(limit.1)
                        >= U256::from(amount) * U256::from(limit.0)
                };
                let (amount, out) = pool.trade_at_price(limit, side).unwrap();
                assert_eq!(pool.quote(amount, side), Some(out));
                assert!(good(amount, out), "{name} {side} {part}");
                if amount == pool.max_in(side) {
                    continue;
                }
                let more = pool.quote(amount + 1, side);
                assert!(
                    !more.is_some_and(|out| good(amount + 1, out)),
                    "{name} {side} {part}"
                );
            }
            let above = ((price * 1.001 * UNIT as f64) as u128, UNIT);
            assert_eq!(pool.trade_at_price(above, side), None, "{name} {side}");
        });
    }

    #[test]
    fn the_last_unit_gets_the_price_asked_for() {
        each(|name, pool, side| {
            let price = pool.price(side);
            assert_eq!(pool.trade_down_to(price * 1.01, side), None);
            // Straight lines join the samples, so their price goes in steps.
            if matches!(pool, AnyPool::Sampled(_)) {
                return;
            }
            for part in [0.999, 0.99, 0.95] {
                let (amount, out) = pool.trade_down_to(price * part, side).unwrap();
                assert_eq!(pool.quote(amount, side), Some(out));
                let near = amount / 10_000;
                if amount + near > pool.max_in(side) {
                    continue;
                }
                let [low, high] = [amount - near, amount + near].map(|a| pool.quote(a, side));
                let last = (high.unwrap() - low.unwrap()) as f64 / (2 * near) as f64;
                assert!(
                    (last / (price * part) - 1.0).abs() < 1e-5,
                    "{name} {side} {part}"
                );
            }
        });
    }
}
