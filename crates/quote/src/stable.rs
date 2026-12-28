//! Curve pools for tokens of about equal value ("StableSwap").
//!
//! With balances `x` scaled to a common unit and `n` tokens, a pool keeps this true for a fixed
//! `D`: `a * sum(x) + D = a * D + D^(n+1) / (n^n * prod(x))`. The contracts solve it in integers
//! by Newton's method, so equal quotes need the same steps in the same order.

use crate::{route::Trade, wire};
use ruint::aliases::U256;
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, sync::OnceLock};

const FEE_UNIT: u64 = 10_000_000_000;
const RATE_UNIT: u64 = 1_000_000_000_000_000_000;
const MAX_STEPS: usize = 255;
/// A Newton step this small, relative to the balance, is the last one worth taking.
const SMALL_STEP: f64 = 1e-9;

/// What the contract stores.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StableState {
    /// What traders can reach, without the fees set aside for Curve.
    #[serde(with = "wire")]
    pub balances: Vec<u128>,
    /// Turns each balance into the common unit: 10^(36 - decimals).
    #[serde(with = "wire")]
    pub rates: Vec<U256>,
    /// Amplification as the contract holds it, at the time of the quote.
    pub amp: u64,
    /// In units of 1e-10, like all fees here.
    pub fee: u64,
    /// How much the fee grows as the pool leaves balance. Zero if it does not.
    pub offpeg: u64,
    /// Share of the fee set aside for Curve.
    pub admin_fee: u64,
    /// The first pools hold `amp` without decimals, and round in another order.
    pub legacy: bool,
}

#[derive(Clone)]
pub struct StablePool {
    state: StableState,
    /// Balances in the common unit.
    scaled: Vec<U256>,
    d: U256,
    // The rest is in floating point, for the search. Balances are shares of `D` there.
    /// Amount of each token worth `D`.
    whole: Vec<f64>,
    /// How each token turns into each other one, by `from * n + to`.
    /// Worked out when asked for: a pool that came out of a swap is seldom asked for all.
    curves: Vec<OnceLock<Curve>>,
    shares: Vec<f64>,
}

/// The rest follows from the state.
impl std::fmt::Debug for StablePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StablePool").field(&self.state).finish()
    }
}

impl StablePool {
    /// `None` if the pool is empty or its numbers make no sense.
    pub fn new(state: StableState) -> Option<Self> {
        let n = state.balances.len();
        if !(2..=8).contains(&n)
            || state.rates.len() != n
            || state.fee >= FEE_UNIT
            || state.balances.contains(&0)
        {
            return None;
        }
        let scaled: Vec<U256> = state
            .balances
            .iter()
            .zip(&state.rates)
            .map(|(balance, rate)| Some(U256::from(*balance).checked_mul(*rate)? / unit()))
            .collect::<Option<_>>()?;
        if scaled.iter().any(|x| x.is_zero()) {
            return None;
        }
        let d = invariant(&state, &scaled)?;
        let size = f64::from(d);
        let shares: Vec<f64> = scaled.iter().map(|x| f64::from(*x) / size).collect();
        Some(Self {
            curves: vec![OnceLock::new(); n * n],
            shares,
            whole: state
                .rates
                .iter()
                .map(|rate| size * RATE_UNIT as f64 / f64::from(*rate))
                .collect(),
            state,
            scaled,
            d,
        })
    }

    pub fn state(&self) -> &StableState {
        &self.state
    }

    /// Everything in the pool, in the common unit: `D`.
    pub fn size(&self) -> U256 {
        self.d
    }

    /// Output of token `to` for an exact input of token `from`. `None` where the contract
    /// reverts, or on overflow.
    pub fn quote(&self, amount_in: u128, from: usize, to: usize) -> Option<u128> {
        self.exchange(amount_in, from, to).map(|(out, _)| out)
    }

    /// Output for an exact input, and the pool after that swap. `None` also where the swap
    /// leaves the pool so uneven that the contract can no longer use it.
    pub fn swap(&self, amount_in: u128, from: usize, to: usize) -> Option<(u128, Self)> {
        let (out, kept) = self.exchange(amount_in, from, to)?;
        let mut state = self.state.clone();
        state.balances[from] = state.balances[from].checked_add(amount_in)?;
        state.balances[to] = state.balances[to].checked_sub(out)?.checked_sub(kept)?;
        Some((out, Self::new(state)?))
    }

    /// The output, and the fee that leaves the balance for Curve.
    fn exchange(&self, amount_in: u128, from: usize, to: usize) -> Option<(u128, u128)> {
        let n = self.scaled.len();
        if amount_in == 0 || from == to || from >= n || to >= n {
            return None;
        }
        let rate = self.state.rates[to];
        let added = U256::from(amount_in).checked_mul(self.state.rates[from])? / unit();
        let before = self.scaled[from];
        let after = before.checked_add(added)?;
        let left = self.balance_after(from, to, after)?;
        let gross = self.scaled[to]
            .checked_sub(left)?
            .checked_sub(U256::from(1u8))?;
        let half = |a: U256, b: U256| Some(a.checked_add(b)? >> 1);
        let fee = self.fee(half(before, after)?, half(self.scaled[to], left)?)?;
        let taken = gross.checked_mul(fee)? / U256::from(FEE_UNIT);
        let out = gross.checked_sub(taken)?.checked_mul(unit())? / rate;
        let kept = taken.checked_mul(U256::from(self.state.admin_fee))? / U256::from(FEE_UNIT);
        let kept = kept.checked_mul(unit())? / rate;
        Some((u128::try_from(out).ok()?, u128::try_from(kept).ok()?))
    }

    /// Fee at the average balances of a swap.
    fn fee(&self, x: U256, y: U256) -> Option<U256> {
        let base = U256::from(self.state.fee);
        if self.state.offpeg <= FEE_UNIT {
            return Some(base);
        }
        let grown = U256::from(self.state.offpeg).checked_mul(base)?;
        let sum = x.checked_add(y)?;
        let even = U256::from(self.state.offpeg - FEE_UNIT)
            .checked_mul(U256::from(4u8))?
            .checked_mul(x)?
            .checked_mul(y)?
            / sum.checked_mul(sum)?;
        Some(grown / even.checked_add(U256::from(FEE_UNIT))?)
    }

    /// Balance of `to` that keeps `D` once `from` holds `after`.
    fn balance_after(&self, from: usize, to: usize, after: U256) -> Option<U256> {
        let (d, n) = (self.d, U256::from(self.scaled.len()));
        let (a, a_unit) = amplification(&self.state);
        let (mut sum, mut c) = (U256::ZERO, d);
        for (i, balance) in self.scaled.iter().enumerate() {
            if i == to {
                continue;
            }
            let x = if i == from { after } else { *balance };
            sum = sum.checked_add(x)?;
            c = c.checked_mul(d)? / x.checked_mul(n)?;
        }
        let c = c.checked_mul(d)?.checked_mul(a_unit)? / a.checked_mul(n)?;
        let b = sum.checked_add(d.checked_mul(a_unit)? / a)?;
        let mut y = d;
        for _ in 0..MAX_STEPS {
            let last = y;
            let below = (y << 1usize).checked_add(b)?.checked_sub(d)?;
            y = y.checked_mul(y)?.checked_add(c)?.checked_div(below)?;
            if y.abs_diff(last) <= U256::from(1u8) {
                return Some(y);
            }
        }
        None
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, from: usize, to: usize) -> f64 {
        self.curve(from, to).start.rate * self.whole[to] / self.whole[from]
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it.
    /// `near` is an input to start looking from. A close one saves most of the work.
    pub(crate) fn trade_to(&self, rate: f64, from: usize, to: usize, near: f64) -> Trade {
        let curve = self.curve(from, to);
        let target = rate * self.whole[from] / self.whole[to];
        let (mut low, mut high) = (0.0, f64::INFINITY);
        let mut input = near / self.whole[from];
        let mut point = if input > 0.0 {
            curve.at(input)
        } else {
            curve.start
        };
        // Newton on the log of the rate, kept between inputs known to be too small and too large.
        for _ in 0..MAX_STEPS {
            // Far too much input can leave no rate at all, or one below zero. The logarithm would
            // be a NaN, whose sign, and so its order, is not the same on every processor.
            let over = if point.rate > 0.0 {
                (point.rate / target).ln()
            } else {
                f64::NEG_INFINITY
            };
            match over.total_cmp(&0.0) {
                Ordering::Greater => low = input,
                Ordering::Less => high = input,
                Ordering::Equal => break,
            }
            let mut next = input + over / point.fall;
            if !(low..=high).contains(&next) {
                next = (low + high) / 2.0;
            }
            // The rate says nothing about how far to go while the pool is nearly flat.
            next = next.min(2.0 * input + 1.0);
            let step = (next - input).abs() / (curve.x + input);
            if step <= f64::EPSILON {
                break;
            }
            input = next;
            let exact = point.exact;
            point = curve.at(input);
            // Each step squares the error, so the next one would be lost in rounding.
            if exact && step < SMALL_STEP {
                break;
            }
        }
        Trade {
            input: input * self.whole[from],
            output: point.output * self.whole[to],
            slope: self.whole[from] / point.fall,
            gas: 0,
        }
    }

    fn curve(&self, from: usize, to: usize) -> &Curve {
        self.curves[from * self.whole.len() + to]
            .get_or_init(|| Curve::new(&self.state, &self.shares, from, to))
    }
}

/// How one token of a pool turns into another, in shares of `D`. The balance `y` left after the
/// other grows from `x` to `u` solves `y^2 + (b + u - x) * y = c * x / u`.
#[derive(Clone, Debug)]
struct Curve {
    x: f64,
    y: f64,
    b: f64,
    c: f64,
    fee: f64,
    offpeg: f64,
    /// The first unit.
    start: Point,
}

/// A swap of some size.
#[derive(Clone, Copy, Debug, Default)]
struct Point {
    output: f64,
    /// Output for the next unit of input.
    rate: f64,
    /// How fast the log of that rate falls. Above zero.
    fall: f64,
    /// Whether `fall` is the derivative, not a stand-in for one that is not above zero.
    exact: bool,
}

impl Curve {
    fn new(state: &StableState, shares: &[f64], from: usize, to: usize) -> Self {
        let n = shares.len() as f64;
        let (a, a_unit) = amplification(state);
        let a = f64::from(a) / f64::from(a_unit);
        let (mut sum, mut product) = (0.0, 1.0);
        for (i, share) in shares.iter().enumerate() {
            if i != from && i != to {
                sum += share;
                product *= share;
            }
        }
        let (x, y) = (shares[from], shares[to]);
        let mut curve = Self {
            x,
            y,
            b: x + sum + 1.0 / a - 1.0,
            c: 1.0 / (a * n.powf(n) * product * x),
            fee: state.fee as f64 / FEE_UNIT as f64,
            offpeg: (state.offpeg as f64 / FEE_UNIT as f64).max(1.0),
            start: Point::default(),
        };
        curve.start = curve.at(0.0);
        curve
    }

    fn at(&self, input: f64) -> Point {
        let u = self.x + input;
        let b = self.b + input;
        // Solved for the output, not for the balance left, so that small swaps keep precision.
        let k = input * (self.y + self.c / u);
        let m = 2.0 * self.y + b;
        let gross = 2.0 * k / (m + (m * m - 4.0 * k).max(0.0).sqrt());
        let left = self.y - gross;
        let pull = self.c * self.x / (u * u);
        let below = 2.0 * left + b;
        let slope = (left + pull) / below;
        let bend = ((-slope - 2.0 * pull / u) - slope * (1.0 - 2.0 * slope)) / below;
        // The fee depends on how uneven the average balances are.
        let (xs, ys) = (self.x + u, self.y + left);
        let sum = xs + ys;
        let gap = (xs - ys) / sum;
        let gap1 = 2.0 * (ys + xs * slope) / (sum * sum);
        let gap2 = (2.0 * xs * bend * sum - 4.0 * (ys + xs * slope) * (1.0 - slope)) / sum.powi(3);
        let extra = self.offpeg - 1.0;
        let h = 1.0 + extra * (1.0 - gap * gap);
        let h1 = -2.0 * extra * gap * gap1;
        let h2 = -2.0 * extra * (gap1 * gap1 + gap * gap2);
        let fee = self.offpeg * self.fee / h;
        let fee1 = -fee * h1 / h;
        let fee2 = fee * (2.0 * h1 * h1 / (h * h) - h2 / h);
        let rate = slope * (1.0 - fee) - gross * fee1;
        let exact = bend * (1.0 - fee) - 2.0 * slope * fee1 - gross * fee2;
        // On the way back to balance the falling fee can outweigh the curve.
        let steady = bend * (1.0 - fee);
        let fall = if exact < 0.0 { -exact } else { -steady };
        Point {
            output: gross * (1.0 - fee),
            rate,
            fall: fall / rate,
            exact: exact < 0.0,
        }
    }
}

fn unit() -> U256 {
    U256::from(RATE_UNIT)
}

/// The invariant's `a`, and the unit it is in.
fn amplification(state: &StableState) -> (U256, U256) {
    let a = U256::from(state.amp) * U256::from(state.balances.len());
    (a, U256::from(if state.legacy { 1u8 } else { 100 }))
}

/// The contract's `D`.
fn invariant(state: &StableState, scaled: &[U256]) -> Option<U256> {
    let (a, a_unit) = amplification(state);
    let n = U256::from(scaled.len());
    let sum = scaled
        .iter()
        .try_fold(U256::ZERO, |s, x| s.checked_add(*x))?;
    let level = a.checked_mul(sum)? / a_unit;
    let less = a.checked_sub(a_unit)?;
    let mut d = sum;
    for _ in 0..MAX_STEPS {
        let mut p = d;
        for x in scaled {
            let below = if state.legacy { x.checked_mul(n)? } else { *x };
            p = p.checked_mul(d)? / below;
        }
        if !state.legacy {
            p /= n.pow(n);
        }
        let last = d;
        let above = level.checked_add(p.checked_mul(n)?)?.checked_mul(d)?;
        let below = (less.checked_mul(d)? / a_unit)
            .checked_add(p.checked_mul(n.checked_add(U256::from(1u8))?)?)?;
        d = above.checked_div(below)?;
        if d.abs_diff(last) <= U256::from(1u8) {
            return Some(d);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(tokens: [(u128, u32); 3], n: usize, amp: u64, fee: u64, offpeg: u64) -> StablePool {
        StablePool::new(StableState {
            balances: tokens[..n].iter().map(|t| t.0).collect(),
            rates: tokens[..n]
                .iter()
                .map(|t| U256::from(10u8).pow(U256::from(36 - t.1)))
                .collect(),
            amp,
            fee,
            offpeg: offpeg * FEE_UNIT,
            admin_fee: FEE_UNIT / 2,
            legacy: false,
        })
        .unwrap()
    }

    /// Balanced, lopsided, three tokens, steep fee.
    fn pools() -> Vec<StablePool> {
        const M: u128 = 1_000_000;
        let e18 = 10u128.pow(18);
        let (usdc, usdt, dai) = (6, 6, 18);
        vec![
            pool(
                [(5 * M * M, usdc), (5 * M * M, usdt), (0, 0)],
                2,
                200_000,
                1_000_000,
                0,
            ),
            pool(
                [(M * M, usdc), (9 * M * M, usdt), (0, 0)],
                2,
                1_000_000,
                100_000,
                20,
            ),
            pool(
                [(8 * M * M, usdc), (M * M, usdt), (3 * M * e18, dai)],
                3,
                400_000,
                1_500_000,
                5,
            ),
        ]
    }

    #[test]
    fn stable_curve_matches_quotes() {
        for pool in pools() {
            let n = pool.scaled.len();
            for (from, to) in (0..n).flat_map(|i| (0..n).map(move |j| (i, j))) {
                if from == to {
                    continue;
                }
                let first = pool.rate(from, to);
                for share in [1.0 - 1e-6, 0.9999, 0.999, 0.99, 0.9, 0.5, 0.01] {
                    let trade = pool.trade_to(first * share, from, to, 0.0);
                    let input = trade.input as u128;
                    if input < 1_000_000 {
                        continue;
                    }
                    let out = pool.quote(input, from, to).unwrap() as f64;
                    // A fee that grows is rounded down to a whole number of its unit.
                    let coarse = if pool.state.offpeg > 0 { 1e-10 } else { 1e-12 };
                    let rounding = 3.0 + coarse * out;
                    assert!(
                        (out - trade.output).abs() <= rounding + trade.output / trade.input,
                        "{from}->{to} at {share}: {out} not {}",
                        trade.output
                    );
                    // The rate there is the one asked for.
                    let step = input / 30_000 + 1;
                    let more = pool.quote(input + step, from, to).unwrap() as f64;
                    let less = pool.quote(input - step, from, to).unwrap() as f64;
                    let rate = (more - less) / (2 * step) as f64;
                    let noise = 2.0 * rounding / (step as f64 * rate);
                    assert!(
                        (rate / (first * share) - 1.0).abs() < 1e-6 + noise,
                        "{from}->{to} at {share}: rate {rate} not {}",
                        first * share
                    );
                    // And `slope` is how the input grows as the rate falls.
                    let h = 1e-6;
                    let near = pool.trade_to(first * share * (1.0 - h), from, to, trade.input);
                    let slope = (near.input - trade.input) / h;
                    assert!(
                        (slope / trade.slope - 1.0).abs() < 1e-2,
                        "{from}->{to} at {share}: slope {slope} not {}",
                        trade.slope
                    );
                }
            }
        }
    }

    #[test]
    fn stable_swap_never_loses_value() {
        for pool in pools() {
            let (out, after) = pool.swap(1_000_000_000, 0, 1).unwrap();
            assert!(after.d >= pool.d);
            let (back, last) = after.swap(out, 1, 0).unwrap();
            assert!(back < 1_000_000_000 && last.d >= after.d);
        }
    }

    #[test]
    fn stable_rejects_bad_input() {
        let pool = &pools()[2];
        assert_eq!(pool.quote(0, 0, 1), None);
        assert_eq!(pool.quote(1, 0, 0), None);
        assert_eq!(pool.quote(1, 0, 3), None);
        assert!(
            pool.quote(u128::MAX, 2, 1)
                .is_none_or(|out| out < 1_000_000_000_000)
        );
        let mut state = pool.state().clone();
        state.balances[1] = 0;
        assert!(StablePool::new(state).is_none());
    }
}
