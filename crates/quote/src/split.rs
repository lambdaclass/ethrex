//! Splits one trade over several pools of the same two tokens.
//!
//! At the best split every pool in use gives the same marginal rate after fees; otherwise moving
//! a little from one to another would gain. For a given rate each pool answers directly how much
//! to trade, so the search is over that single number (the dual problem of Diamandis et al.,
//! arXiv:2302.04938). A pool priced above that rate is traded the other way, which makes
//! arbitrage part of the same search (Jiang and Wen, arXiv:2604.02909).
//!
//! The search uses floating point. The amounts it returns are then quoted exactly, so rounding
//! can cost a sliver of the optimum but never gives a wrong output.

use crate::{V2Pool, V3Pool};

/// Largest imbalance accepted, relative to the trade. The loss grows with its square.
const TOLERANCE: f64 = 1e-9;
const MAX_ROUNDS: usize = 100;

#[derive(Clone, Copy, Debug)]
pub enum AnyPool<'a> {
    V2(&'a V2Pool),
    V3(&'a V3Pool),
}

impl AnyPool<'_> {
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        match self {
            Self::V2(p) => p.quote(amount_in, zero_for_one),
            Self::V3(p) => p.quote(amount_in, zero_for_one),
        }
    }

    /// Output per unit of input for the first unit, after the fee.
    fn rate(&self, zero_for_one: bool) -> f64 {
        match self {
            Self::V2(p) => p.rate(zero_for_one),
            Self::V3(p) => p.rate(zero_for_one),
        }
    }

    /// `(input, output)` that brings the rate down to `rate`, zero if it starts below.
    fn trade_to(&self, rate: f64, zero_for_one: bool) -> (f64, f64) {
        match self {
            Self::V2(p) => p.trade_to(rate, zero_for_one),
            Self::V3(p) => p.trade_to(rate, zero_for_one),
        }
    }
}

/// One swap of a split. A `reverse` leg spends output token to buy input token, which the other
/// legs then sell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leg {
    pub pool: usize,
    pub reverse: bool,
    pub amount_in: u128,
    pub amount_out: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub legs: Vec<Leg>,
    /// Output token left after paying for the reverse legs. Exact.
    pub amount_out: u128,
}

/// The best split of `amount_in`. `leg_cost` is what each swap costs in output token (gas), so
/// pools that do not earn it are left out. With `amount_in` zero, this looks for arbitrage
/// between the pools, and has no legs if there is none. `None` if the pools cannot fill it.
pub fn split(
    pools: &[AnyPool],
    amount_in: u128,
    zero_for_one: bool,
    leg_cost: u128,
) -> Option<Split> {
    let mut active: Vec<usize> = (0..pools.len()).collect();
    let mut best = solve(pools, &active, amount_in, zero_for_one);
    if leg_cost == 0 {
        return best;
    }
    let net = |s: &Split| s.amount_out as f64 - leg_cost as f64 * s.legs.len() as f64;
    loop {
        // Drop the pool whose absence helps most, until none does.
        let used: Vec<usize> = best.as_ref()?.legs.iter().map(|leg| leg.pool).collect();
        active.retain(|p| used.contains(p));
        let without = |drop: usize| {
            let rest: Vec<usize> = active.iter().copied().filter(|p| *p != drop).collect();
            Some((drop, solve(pools, &rest, amount_in, zero_for_one)?))
        };
        let better = used
            .iter()
            .filter_map(|p| without(*p))
            .max_by(|(_, a), (_, b)| net(a).total_cmp(&net(b)));
        match better {
            Some((drop, s)) if best.as_ref().is_none_or(|b| net(&s) > net(b)) => {
                active.retain(|p| *p != drop);
                best = Some(s);
            }
            _ => return best,
        }
    }
}

fn solve(
    pools: &[AnyPool],
    active: &[usize],
    amount_in: u128,
    zero_for_one: bool,
) -> Option<Split> {
    // Input token still unsold when every pool trades down (or up) to `rate`.
    let total = amount_in as f64;
    let unsold = |rate: f64| {
        active.iter().fold(total, |left, i| {
            let (sold, _) = pools[*i].trade_to(rate, zero_for_one);
            let (_, bought) = pools[*i].trade_to(1.0 / rate, !zero_for_one);
            left - sold + bought
        })
    };
    // At the best starting rate nothing is sold yet. Go down until too much is.
    let top = active
        .iter()
        .map(|i| pools[*i].rate(zero_for_one))
        .fold(0.0, f64::max);
    if top <= 0.0 {
        return (amount_in == 0).then(Split::default);
    }
    let (mut hi, mut left_hi) = (0.0, unsold(top));
    let mut rate = top;
    if left_hi > 0.0 {
        let mut step = 1e-4;
        let (mut lo, mut left_lo) = loop {
            let left = unsold(top * f64::exp(-step));
            if left <= 0.0 {
                break (-step, left);
            }
            (hi, left_hi) = (-step, left);
            step *= 4.0;
            if step > 100.0 {
                return None;
            }
        };
        // False position on the log of the rate, halving the end that stays put (Illinois).
        let scale = total.max(left_hi);
        let mut side = 0;
        for _ in 0..MAX_ROUNDS {
            let mid = (lo * left_hi - hi * left_lo) / (left_hi - left_lo);
            rate = top * f64::exp(mid);
            let left = unsold(rate);
            if left.abs() <= scale * TOLERANCE || mid <= lo || mid >= hi {
                break;
            }
            if left > 0.0 {
                (hi, left_hi) = (mid, left);
                if side == 1 {
                    left_lo /= 2.0;
                }
                side = 1;
            } else {
                (lo, left_lo) = (mid, left);
                if side == -1 {
                    left_hi /= 2.0;
                }
                side = -1;
            }
        }
    }
    settle(pools, active, amount_in, zero_for_one, rate)
}

/// Whole amounts at `rate`, quoted exactly.
fn settle(
    pools: &[AnyPool],
    active: &[usize],
    amount_in: u128,
    zero_for_one: bool,
    rate: f64,
) -> Option<Split> {
    let mut legs = Vec::with_capacity(active.len());
    let (mut to_sell, mut spent) = (amount_in, 0u128);
    for pool in active.iter().copied() {
        let amount = pools[pool].trade_to(1.0 / rate, !zero_for_one).0 as u128;
        // Too small to buy anything counts as not trading.
        if let Some(bought) = pools[pool]
            .quote(amount, !zero_for_one)
            .filter(|out| *out > 0)
        {
            legs.push(Leg {
                pool,
                reverse: true,
                amount_in: amount,
                amount_out: bought,
            });
            to_sell = to_sell.checked_add(bought)?;
            spent = spent.checked_add(amount)?;
        }
    }
    let mut sales: Vec<(usize, u128)> = active
        .iter()
        .map(|p| (*p, pools[*p].trade_to(rate, zero_for_one).0 as u128))
        .filter(|(_, amount)| *amount > 0)
        .collect();
    // The search leaves a sliver over or short. The largest leg takes it.
    let planned = sales
        .iter()
        .try_fold(0u128, |sum, (_, a)| sum.checked_add(*a))?;
    if let Some((_, largest)) = sales.iter_mut().max_by_key(|(_, amount)| *amount) {
        *largest = (*largest + to_sell).checked_sub(planned)?;
    } else if to_sell > 0 {
        return None;
    }
    let mut received = 0u128;
    for (pool, amount) in sales {
        let out = pools[pool].quote(amount, zero_for_one)?;
        received = received.checked_add(out)?;
        legs.push(Leg {
            pool,
            reverse: false,
            amount_in: amount,
            amount_out: out,
        });
    }
    match received.checked_sub(spent) {
        Some(amount_out) => Some(Split { legs, amount_out }),
        // Rounding ate an arbitrage of a few units.
        None => (amount_in == 0).then(Split::default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E18: u128 = 10u128.pow(18);

    fn pool(reserve0: u128, reserve1: u128) -> V2Pool {
        V2Pool { reserve0, reserve1 }
    }

    fn spent_and_sold(s: &Split) -> (u128, u128, u128) {
        s.legs.iter().fold((0, 0, 0), |(sold, bought, spent), l| {
            if l.reverse {
                (sold, bought + l.amount_out, spent + l.amount_in)
            } else {
                (sold + l.amount_in, bought, spent)
            }
        })
    }

    #[test]
    fn beats_every_split_on_a_fine_grid() {
        let (a, b) = (pool(1_000 * E18, 2_000 * E18), pool(300 * E18, 601 * E18));
        let pools = [AnyPool::V2(&a), AnyPool::V2(&b)];
        for total in [E18 / 100, E18, 50 * E18, 5_000 * E18] {
            let s = split(&pools, total, true, 0).unwrap();
            let (sold, bought, _) = spent_and_sold(&s);
            assert_eq!(sold, total + bought);
            let grid = (0..=10_000u128)
                .map(|k| {
                    let x = total / 10_000 * k;
                    let q = |p: &V2Pool, x| p.quote(x, true).unwrap_or(0);
                    q(&a, x) + q(&b, total - x)
                })
                .max()
                .unwrap();
            assert!(
                s.amount_out + 2 >= grid,
                "{total}: {} < {grid}",
                s.amount_out
            );
        }
    }

    #[test]
    fn finds_arbitrage_only_when_there_is_some() {
        let fair = pool(1_000 * E18, 2_000 * E18);
        let near = pool(500 * E18, 1_001 * E18); // Within the two fees.
        let far = pool(500 * E18, 1_100 * E18);
        let none = split(&[AnyPool::V2(&fair), AnyPool::V2(&near)], 0, true, 0).unwrap();
        assert_eq!(none, Split::default());
        let s = split(&[AnyPool::V2(&fair), AnyPool::V2(&far)], 0, true, 0).unwrap();
        let (sold, bought, spent) = spent_and_sold(&s);
        assert_eq!(sold, bought);
        assert!(spent > 0 && s.amount_out > 0);
        // Folding it into a trade beats trading alone.
        let both = [AnyPool::V2(&fair), AnyPool::V2(&far)];
        let with = split(&both, E18, true, 0).unwrap().amount_out;
        assert!(with > far.quote(E18, true).unwrap() + s.amount_out * 9 / 10);
    }

    #[test]
    fn leaves_out_pools_that_do_not_earn_their_gas() {
        let (a, b) = (pool(1_000 * E18, 2_000 * E18), pool(10 * E18, 20 * E18));
        let pools = [AnyPool::V2(&a), AnyPool::V2(&b)];
        assert_eq!(split(&pools, E18, true, 0).unwrap().legs.len(), 2);
        let s = split(&pools, E18, true, E18 / 100).unwrap();
        assert_eq!(s.legs.len(), 1);
        assert_eq!(s.amount_out, a.quote(E18, true).unwrap());
    }

    #[test]
    fn refuses_what_it_cannot_fill() {
        assert_eq!(split(&[], 1, true, 0), None);
        assert_eq!(split(&[], 0, true, 0), Some(Split::default()));
    }
}
