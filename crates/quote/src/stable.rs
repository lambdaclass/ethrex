//! Curve pools for tokens of about equal value ("StableSwap").
//!
//! With balances `x` scaled to a common unit and `n` tokens, a pool keeps this true for a fixed
//! `D`: `a * sum(x) + D = a * D + D^(n+1) / (n^n * prod(x))`. The contracts solve it in integers
//! by Newton's method, so equal quotes need the same steps in the same order, or a proof that those
//! steps end where a shorter way does: see [`balance_at_once`] and [`invariant_at_once`].

use crate::{
    math::{div, mul},
    route::Trade,
    wire,
};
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
    /// Worked out when asked for: a pool that came out of a swap is seldom searched.
    search: OnceLock<Box<Search>>,
}

/// A pool in floating point, for the search. Balances are shares of `D` there.
#[derive(Clone, Debug)]
struct Search {
    /// Amount of each token worth `D`.
    whole: Vec<f64>,
    /// How each token turns into each other one, by `from * n + to`, once asked for.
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
        Self::close_to(state, None)
    }

    /// As [`Self::new`], with a guess at `D` that makes it faster if it is close.
    fn close_to(state: StableState, guess: Option<U256>) -> Option<Self> {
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
            .map(|(balance, rate)| div(mul(U256::from(*balance), *rate)?, unit()))
            .collect::<Option<_>>()?;
        if scaled.iter().any(|x| x.is_zero()) {
            return None;
        }
        let d = invariant(&state, &scaled, guess)?;
        Some(Self {
            state,
            scaled,
            d,
            search: OnceLock::new(),
        })
    }

    fn search(&self) -> &Search {
        self.search.get_or_init(|| {
            let (n, size) = (self.scaled.len(), f64::from(self.d));
            let worth = |rate: &U256| size * RATE_UNIT as f64 / f64::from(*rate);
            Box::new(Search {
                whole: self.state.rates.iter().map(worth).collect(),
                curves: vec![OnceLock::new(); n * n],
                shares: self.scaled.iter().map(|x| f64::from(*x) / size).collect(),
            })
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
        // Only the fee that stays changes `D`.
        Some((out, Self::close_to(state, Some(self.d))?))
    }

    /// The output, and the fee that leaves the balance for Curve.
    fn exchange(&self, amount_in: u128, from: usize, to: usize) -> Option<(u128, u128)> {
        let n = self.scaled.len();
        if amount_in == 0 || from == to || from >= n || to >= n {
            return None;
        }
        let rate = self.state.rates[to];
        let added = div(mul(U256::from(amount_in), self.state.rates[from])?, unit())?;
        let before = self.scaled[from];
        let after = before.checked_add(added)?;
        let left = self.balance_after(from, to, after)?;
        let gross = self.scaled[to]
            .checked_sub(left)?
            .checked_sub(U256::from(1u8))?;
        let half = |a: U256, b: U256| Some(a.checked_add(b)? >> 1);
        let fee = self.fee(half(before, after)?, half(self.scaled[to], left)?)?;
        let share = |of: U256, part: U256| div(mul(of, part)?, U256::from(FEE_UNIT));
        let taken = share(gross, fee)?;
        let out = div(mul(gross.checked_sub(taken)?, unit())?, rate)?;
        let kept = share(taken, U256::from(self.state.admin_fee))?;
        let kept = div(mul(kept, unit())?, rate)?;
        Some((u128::try_from(out).ok()?, u128::try_from(kept).ok()?))
    }

    /// Fee at the average balances of a swap.
    fn fee(&self, x: U256, y: U256) -> Option<U256> {
        let base = U256::from(self.state.fee);
        if self.state.offpeg <= FEE_UNIT {
            return Some(base);
        }
        let grown = mul(U256::from(self.state.offpeg), base)?;
        let sum = x.checked_add(y)?;
        let even = mul(U256::from(self.state.offpeg - FEE_UNIT), U256::from(4u8))?;
        let even = div(mul(mul(even, x)?, y)?, mul(sum, sum)?)?;
        div(grown, even.checked_add(U256::from(FEE_UNIT))?)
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
            c = div(mul(c, d)?, mul(x, n)?)?;
        }
        let c = div(mul(mul(c, d)?, a_unit)?, mul(a, n)?)?;
        let b = sum.checked_add(div(mul(d, a_unit)?, a)?)?;
        balance_at_once(b, c, d).or_else(|| balance_by_steps(b, c, d))
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, from: usize, to: usize) -> f64 {
        let whole = &self.search().whole;
        self.curve(from, to).start.rate * whole[to] / whole[from]
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it.
    /// `near` is an input to start looking from. A close one saves most of the work.
    pub(crate) fn trade_to(&self, rate: f64, from: usize, to: usize, near: f64) -> Trade {
        let curve = self.curve(from, to);
        let whole = &self.search().whole;
        let target = rate * whole[from] / whole[to];
        let (mut low, mut high) = (0.0, f64::INFINITY);
        let mut input = near / whole[from];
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
            input: input * whole[from],
            output: point.output * whole[to],
            slope: whole[from] / point.fall,
            gas: 0,
        }
    }

    fn curve(&self, from: usize, to: usize) -> &Curve {
        let search = self.search();
        search.curves[from * search.whole.len() + to]
            .get_or_init(|| Curve::new(&self.state, &search.shares, from, to))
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

/// The contract's loop for a balance.
fn balance_by_steps(b: U256, c: U256, d: U256) -> Option<U256> {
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

/// Tries at coming close enough for a proof. The second makes up for what floating point lacks.
const TRIES: usize = 3;

/// Where the contract's loop for a balance ends, without the loop. `None` if it cannot be told.
///
/// The loop goes from `y = d` to `floor(h(y))` until that moves it by one at most, where
/// `h(y) = (y^2 + c) / (2y + b - d)`. With `R` the positive root of `y^2 + (b - d) * y = c`,
/// `e = y - R` and `S = 2R + b - d`:
///
/// - `h(y) = R + e^2 / (S + 2e)`, so no step ends below `floor(R)`.
/// - `h(y) - y = -e * (S + e) / (S + 2e)`. That is at least `|e| / 2` in size, and at least `|e|`
///   below `R`. So the loop ends only from a `y` with `|e| <= 2`, and there `h(y) <= R + 4 / (S - 4)`.
///
/// So it ends on `floor(R)` if `R` is not within `4 / (S - 4)` of the next whole number. One step
/// from a close `y` tells `R` well enough to see that: `e` is at most twice what the step moves.
fn balance_at_once(b: U256, c: U256, d: U256) -> Option<U256> {
    // Nothing on the way overflows: no step goes above `d + c / (d + b)`, which is below 2^127. From
    // there each at least halves `e`, so the contract's limit on steps is far away too.
    if d.bit_len() > 125 || b.bit_len() > 125 || c.bit_len() > 250 || c >> 125 >= d + b {
        return None;
    }
    let slope = if b >= d {
        f64::from(b - d)
    } else {
        -f64::from(d - b)
    };
    let product = f64::from(c);
    let root = slope.mul_add(slope, 4.0 * product).sqrt();
    // Without taking a number from one close to it.
    let close = if slope > 0.0 {
        2.0 * product / (slope + root)
    } else {
        (root - slope) / 2.0
    };
    let mut y = U256::from(close as u128);
    for _ in 0..TRIES {
        if y.bit_len() > 127 {
            return None;
        }
        let below = ((y << 1usize) + b).checked_sub(d)?;
        if below.is_zero() {
            return None;
        }
        let above = mul(y, y)? + c;
        let next = div(above, below)?;
        let left = above - mul(next, below)?;
        let off = (y.abs_diff(next) + U256::ONE) << 1usize;
        if off.bit_len() <= 120
            && mul(off, off)? <= left
            && left + U256::from(9u8) <= below
            && (off << 2usize) + U256::from(16u8) <= below
        {
            return Some(next);
        }
        y = next;
    }
    None
}

/// Where the contract's loop for `D` ends, without the loop. `None` if it cannot be told.
///
/// The loop goes from `sum` to `floor(h(d))` until that moves it by one at most. But for rounding,
/// `h` is Newton's step `N` for `F(d) = (A - 1) * d + P(d) - level`, where `P(d)` is `d^(n+1)` over
/// `n^n` and all balances. `F` rises ever faster, so with `D` its root and `e = d - D`:
///
/// - `N(d) = D + k * e^2` with `k` from zero to `n / d`, for any `d` here: they are within 2%.
/// - `|N(d) - d| >= |e| / (n + 1)`.
/// - Rounding makes `P` too small by up to some `lost`, and `(A - 1) * d` by up to one. So `h - N` is
///   between `-u` and `t + u`, with `t = d * (1 + lost) / below` and `u` that part of `|N - d|` which
///   `1 + (n + 1) * lost` is of `below`, the divisor in `h`.
///
/// The loop starts above `D` and ends from a `d` that `h` moves by less than two. So `e` is at most
/// `last = (n + 1) * (2 + t + u)` there, and it ends within `t + u + k * last^2` of `D`. One step from a
/// close `d` tells `D` as well, by the same bounds. If no whole number is that near, all steps that
/// could be the last end on the same one.
fn invariant_at_once(
    state: &StableState,
    scaled: &[U256],
    [sum, level, less]: [U256; 3],
    guess: Option<U256>,
) -> Option<U256> {
    let (_, a_unit) = amplification(state);
    let n = scaled.len();
    let (count, tokens) = (U256::from(n), n as f64);
    // Steps from above only: the first is at the sum, which is close to `D` in any pool that is not
    // nearly empty of a token.
    let near = |d: U256| f64::from(sum) <= f64::from(d) * 1.01;
    if sum.bit_len() > 120 || less.is_zero() {
        return None;
    }
    let mut close = f64::from(guess.unwrap_or(sum));
    let (steep, goal) = (f64::from(less) / f64::from(a_unit), f64::from(level));
    for _ in 0..8 {
        let part = |p: f64, x: &U256| p * close / (f64::from(*x) * tokens);
        let p = scaled.iter().fold(close, part);
        let next = (goal + tokens * p) * close / (steep * close + (tokens + 1.0) * p);
        let moved = (next - close).abs();
        close = next;
        if moved <= close * 1e-9 {
            break;
        }
    }
    // Not a number fails too.
    if !(close >= 1.0 && close <= 2f64.powi(120)) {
        return None;
    }
    let mut d = U256::from(close as u128);
    // Room for the contract's own numbers, which are at most a tenth larger on the way.
    let fits = |x: U256, y: U256| x.bit_len() + y.bit_len() <= 250;
    for _ in 0..TRIES {
        let size = f64::from(d);
        let (mut p, mut lost) = (d, 0.0);
        for x in scaled {
            let below = if state.legacy { mul(*x, count)? } else { *x };
            if !fits(p, d) {
                return None;
            }
            p = div(mul(p, d)?, below)?;
            lost = lost * size / f64::from(below) + 1.0;
        }
        if !state.legacy {
            p = div(p, count.pow(count))?;
            lost = lost / tokens.powi(n as i32) + 1.0;
        }
        let above = level.checked_add(mul(p, count)?)?;
        if !fits(above, d) || !fits(less, d) || p.is_zero() {
            return None;
        }
        let below = div(mul(less, d)?, a_unit)?.checked_add(mul(p, count + U256::ONE)?)?;
        let above = mul(above, d)?;
        let next = div(above, below)?;
        let left = above - mul(next, below)?;
        let whole = f64::from(below);
        let rounding = (1.0 + (tokens + 1.0) * lost) / whole;
        if rounding > 1e-3 {
            return None;
        }
        let moved = f64::from(d.abs_diff(next)) + 1.0;
        let t = size * (1.0 + lost) / whole;
        let off = (tokens + 1.0) * (moved + t) * 1.01;
        let last = (tokens + 1.0) * (2.0 + 2.0 * t) * 1.01;
        // Twice what the bounds ask for, as they are for a `d` a little away from this one.
        let margin = 2.0 * tokens / size * (off * off + last * last)
            + 4.0 * t
            + 4.0 * rounding * (off + last)
            + 1e-9;
        let part = f64::from(left) / whole;
        if off < size / 200.0 && part >= margin && part <= 1.0 - margin && near(next) {
            return Some(next);
        }
        d = next;
    }
    None
}

/// The contract's `D`. `guess` can be anything: it only makes a close one faster to find.
fn invariant(state: &StableState, scaled: &[U256], guess: Option<U256>) -> Option<U256> {
    let start = start(state, scaled)?;
    invariant_at_once(state, scaled, start, guess)
        .or_else(|| invariant_by_steps(state, scaled, start))
}

/// The sum of the balances, and what of `a` the loop for `D` needs: `a * sum` and `a - 1`.
fn start(state: &StableState, scaled: &[U256]) -> Option<[U256; 3]> {
    let (a, a_unit) = amplification(state);
    let sum = scaled
        .iter()
        .try_fold(U256::ZERO, |s, x| s.checked_add(*x))?;
    let level = div(mul(a, sum)?, a_unit)?;
    Some([sum, level, a.checked_sub(a_unit)?])
}

/// The contract's loop for `D`.
fn invariant_by_steps(
    state: &StableState,
    scaled: &[U256],
    [sum, level, less]: [U256; 3],
) -> Option<U256> {
    let (_, a_unit) = amplification(state);
    let n = U256::from(scaled.len());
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

    /// Roots just below, on and above whole numbers, where one unit decides.
    #[test]
    fn balances_next_to_whole_numbers_are_the_loops_own() {
        let u = |n: u128| U256::from(n);
        let odd = 276_153_990_377_032u128;
        let c = "892967142221630483407928".parse::<U256>().unwrap();
        let slow = balance_by_steps(u(odd), c, u(odd)).unwrap();
        assert!(balance_at_once(u(odd), c, u(odd)).is_none_or(|y| y == slow));
        let (mut seed, mut told) = (9u64, 0);
        for i in 0..200_000u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let d = u128::from(seed) << (i % 40) | 1 << 20;
            let root = d / u128::from(1 + seed % 9) + 1;
            let b = d / u128::from(1 + seed % 5) + u128::from(seed % 1_000);
            // `root^2 + (b - d) * root`, less or more by a little.
            let Some(whole) = (u(root) * (u(root) + u(b))).checked_sub(u(root) * u(d)) else {
                continue;
            };
            for off in 0..12u8 {
                let near = U256::from(off);
                for c in [whole.saturating_sub(near), whole + near] {
                    let fast = balance_at_once(u(b), c, u(d));
                    let slow = balance_by_steps(u(b), c, u(d));
                    assert!(
                        fast.is_none() || fast == slow,
                        "{b} {c} {d}: {fast:?} {slow:?}"
                    );
                    told += usize::from(fast.is_some());
                }
            }
        }
        assert!(told > 100_000, "{told}");
    }

    /// The short ways and the contract's loops, on pools of every size and balance. More rounds with
    /// `QUOTE_ROUNDS`.
    #[test]
    fn short_ways_end_where_the_loops_do() {
        let rounds = std::env::var("QUOTE_ROUNDS").ok();
        let rounds: u64 = rounds.and_then(|n| n.parse().ok()).unwrap_or(20_000);
        let mut seed = 7u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Of any size up to so many bits.
        let mut sized = move |bits: u64| {
            let bits = 1 + random() % bits;
            let n = u128::from(random()) << 64 | u128::from(random());
            U256::from((n | 1 << 127) >> (128 - bits))
        };
        let (mut at_once, mut all) = ([0; 2], [0; 2]);
        for round in 0..rounds {
            let n = 2 + (round % 7) as usize;
            let amp = 1 + sized(24).to::<u64>();
            let legacy = round % 3 == 0;
            // Close to balance, as real pools are, or anything.
            let size = sized(120);
            let scaled: Vec<U256> = (0..n)
                .map(|_| match round % 5 {
                    0 => sized(110) + U256::ONE,
                    1 => size + sized(size.bit_len().max(1) as u64),
                    2 => (size >> (sized(5).to::<usize>() % 12)) + U256::ONE,
                    _ => size + (sized(100) % (size / U256::from(3u8) + U256::ONE)),
                })
                .collect();
            let state = StableState {
                balances: vec![1; n],
                rates: vec![unit(); n],
                amp,
                fee: 0,
                offpeg: 0,
                admin_fee: 0,
                legacy,
            };
            let Some(from) = start(&state, &scaled) else {
                continue;
            };
            let slow = invariant_by_steps(&state, &scaled, from);
            let guess = slow.map(|d| d + sized(60));
            for guess in [None, guess, Some(sized(120))] {
                let fast = invariant_at_once(&state, &scaled, from, guess);
                assert!(
                    fast.is_none() || fast == slow,
                    "{fast:?} {slow:?} {state:?} {scaled:?}"
                );
                all[0] += 1;
                at_once[0] += usize::from(fast.is_some());
            }
            let Some(d) = slow.filter(|d| !d.is_zero()) else {
                continue;
            };
            let mut pool = StablePool {
                state,
                scaled,
                d,
                search: OnceLock::new(),
            };
            pool.d = d;
            for after in [
                pool.scaled[0] + sized(110),
                pool.scaled[0] + U256::ONE,
                pool.scaled[0] * U256::from(3u8),
            ] {
                let (a, a_unit) = amplification(&pool.state);
                let many = U256::from(n);
                let (mut sum, mut c) = (after, d);
                let mut odd = false;
                for (i, x) in pool.scaled.iter().enumerate().filter(|(i, _)| *i != 1) {
                    let x = if i == 0 { after } else { *x };
                    if i != 0 {
                        sum += x;
                    }
                    match c.checked_mul(d) {
                        Some(product) => c = product / (x * many),
                        None => odd = true,
                    }
                }
                let Some(c) = c.checked_mul(d).and_then(|c| c.checked_mul(a_unit)) else {
                    continue;
                };
                if odd {
                    continue;
                }
                let (b, c) = (sum + d * a_unit / a, c / (a * many));
                let (fast, slow) = (balance_at_once(b, c, d), balance_by_steps(b, c, d));
                assert!(
                    fast.is_none() || fast == slow,
                    "{fast:?} {slow:?} {b} {c} {d}"
                );
                assert_eq!(pool.balance_after(0, 1, after), slow);
                all[1] += 1;
                at_once[1] += usize::from(fast.is_some());
            }
        }
        println!("at once: {at_once:?} of {all:?}");
        assert!(
            at_once[0] * 4 > all[0] && at_once[1] * 4 > all[1] * 3,
            "{at_once:?} of {all:?}"
        );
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
