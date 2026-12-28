//! Questions about one pool from the other side: not what an amount gives, but how much can go in
//! before the price is no longer good enough.
//!
//! Prices are units of the token bought for each unit of the token sold, after the fee, in the
//! smallest units of both.

use crate::{AnyPool, math::float_below, route::Near, v2::MAX_RESERVE};
use ruint::aliases::U256;

/// Tries at closing in on a price in floating point. It takes about eight.
const TRIES: usize = 64;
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

    /// The largest input it can quote. For V3 pools it can be one unit less than that.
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

    /// The largest trade that gets at least `price.0` for every `price.1` put in, as input and
    /// output. One unit more would get less, or be more than the pool can quote. `None` if even
    /// the smallest trades get less.
    ///
    /// Trades so small that rounding eats much of them do not count.
    pub fn trade_at_price(&self, price: (u128, u128), zero_for_one: bool) -> Option<(u128, u128)> {
        let good = |amount: u128| {
            let out = self.quote(amount, zero_for_one);
            out.is_some_and(|out| {
                U256::from(out) * U256::from(price.1) >= U256::from(amount) * U256::from(price.0)
            })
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
        let (mut low, mut high) = (guess, guess);
        let amount = if good(guess) {
            let above = (0..128).map(|i| guess.saturating_add(step(i)));
            for amount in above {
                high = amount;
                if !good(amount) {
                    break;
                }
                low = amount;
            }
            last(low, high, good)
        } else {
            let below = (0..128).map_while(|i| guess.checked_sub(step(i)));
            // From one down to nothing, which is no trade.
            for amount in below.chain([0]) {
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

/// The largest amount that is good, between one that is and one that is not.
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

    #[test]
    fn one_unit_more_would_get_a_worse_price() {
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
