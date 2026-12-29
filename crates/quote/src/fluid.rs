//! Fluid DEX pools.
//!
//! The liquidity of these pools is lent out or borrowed. A pool has up to two halves: deposits
//! that a swap turns from one token into the other, and debts that it does the same to. Each
//! half swaps like Uniswap V2 on reserves larger than the real ones, which keeps its price in a
//! range. A swap is split between the halves so that both end at one price.
//!
//! The contract counts in units of 1e-12 of a token, whatever the token's decimals.

use crate::wire;
use crate::{math::float_below, route::Trade};
use ruint::aliases::U256;
use serde::{Deserialize, Serialize};

const FEE_UNIT: u32 = 1_000_000;
/// The part of the fee kept by the protocol is a percentage of the fee.
const CUT_UNIT: u32 = 100_000_000;
const PRICE_UNIT: u128 = 10u128.pow(27);
/// Smallest and largest input, in the contract's units, and the smallest in the token's.
const MIN_IN: u128 = 1_000_000;
const MAX_IN: u128 = (1 << 96) - 1;
const MIN_RAW: u128 = 100;
/// A swap must leave this share of the value of one token in the other.
const THINNEST: u128 = 10_000;
/// Largest price change since the last swap of an earlier block, in 1e-18: 5%.
const MAX_MOVE: u128 = 5 * 10u128.pow(16);
const MOVE_UNIT: u128 = 10u128.pow(18);

/// One half of a pool, token0 first, in the contract's units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserves {
    /// What the half can pay out.
    #[serde(with = "wire")]
    pub real: [u128; 2],
    /// What its price comes from.
    #[serde(with = "wire")]
    pub imaginary: [u128; 2],
}

/// What the lending layer underneath lets a pool do with one token, in the token's own units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    #[serde(with = "wire")]
    pub deposit: u128,
    #[serde(with = "wire")]
    pub withdraw: u128,
    #[serde(with = "wire")]
    pub borrow: u128,
    #[serde(with = "wire")]
    pub pay_back: u128,
    /// The smallest amount of any of these.
    #[serde(with = "wire")]
    pub least: u128,
}

/// A pool's state as its contract reports it for one block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FluidState {
    pub deposits: Option<Reserves>,
    pub debts: Option<Reserves>,
    /// Token1 per token0, times 1e27: the middle of the range, and after the last swap.
    #[serde(with = "wire")]
    pub center_price: U256,
    #[serde(with = "wire")]
    pub last_price: U256,
    /// In 1e-6.
    pub fee: u32,
    /// Percentage of the fee kept by the protocol.
    pub cut: u32,
    /// The contract's units per unit of each token, as a fraction.
    #[serde(with = "wire")]
    pub scale: [(u128, u128); 2],
    pub limits: [Limits; 2],
}

#[derive(Clone, Copy, Debug)]
struct Half {
    reserves: Reserves,
    /// Square root of the product of the imaginary reserves, times 1e9.
    root: U256,
}

/// How far a pool can go one way.
#[derive(Clone, Copy, Debug, Default)]
struct Reach {
    min_in: u128,
    max_in: u128,
    /// Rate once `max_in` is sold.
    rate: f64,
}

#[derive(Clone, Debug)]
pub struct FluidPool {
    state: FluidState,
    halves: [Option<Half>; 2],
    /// Selling token0, then token1.
    reach: [Reach; 2],
}

impl FluidPool {
    /// `None` if the contract could not swap in this state.
    pub fn new(state: FluidState) -> Option<Self> {
        let half = |reserves: Option<Reserves>| {
            let Some(reserves) = reserves else {
                return Some(None);
            };
            let [a, b] = reserves.imaginary.map(U256::from);
            let root = sqrt((a * b).checked_mul(U256::from(MOVE_UNIT))?);
            Some(Some(Half { reserves, root }))
        };
        let sane = state.fee < FEE_UNIT
            && state.cut <= 100
            && !state.center_price.is_zero()
            && state.scale.iter().all(|(num, den)| *num > 0 && *den > 0);
        if !sane {
            return None;
        }
        let mut pool = Self {
            halves: [half(state.deposits)?, half(state.debts)?],
            state,
            reach: [Reach::default(); 2],
        };
        pool.reach = [true, false].map(|zero_for_one| pool.measure(zero_for_one));
        Some(pool)
    }

    pub fn state(&self) -> &FluidState {
        &self.state
    }

    /// Largest input known to fit, within a millionth. Zero if the pool cannot swap this way.
    pub fn max_in(&self, zero_for_one: bool) -> u128 {
        self.reach[usize::from(!zero_for_one)].max_in
    }

    /// Smallest input the contract takes.
    pub fn min_in(&self, zero_for_one: bool) -> u128 {
        self.reach[usize::from(!zero_for_one)].min_in
    }

    /// Output for an exact input. `None` where the contract refuses.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        let (i, o) = sides(zero_for_one);
        let (num, den) = self.state.scale[i];
        let amount = U256::from(amount_in) * U256::from(num) / U256::from(den);
        let amount = u128::try_from(amount).ok()?;
        if amount_in < MIN_RAW || !(MIN_IN..=MAX_IN).contains(&amount) {
            return None;
        }
        let imaginary = |half: Option<Half>| half.map_or(0, |h| h.reserves.imaginary[i]);
        let depth = imaginary(self.halves[0]).checked_add(imaginary(self.halves[1]))?;
        if amount > depth / 2 {
            return None;
        }
        let parts = self.split(amount, i)?;
        let limits = &self.state.limits;
        let mut outs = [0u128; 2];
        for ((half, part), out) in self.halves.iter().zip(parts).zip(&mut outs) {
            if let Some(half) = half
                && part > 0
            {
                *out = self.half_out(half, part, zero_for_one)?;
            }
        }
        let paid = parts.map(|part| self.after_cut(part));
        if !self.near_last_price(paid, outs, zero_for_one)? {
            return None;
        }
        let raw = |units: u128, t: usize| {
            let (num, den) = self.state.scale[t];
            u128::try_from(U256::from(units) * U256::from(den) / U256::from(num)).ok()
        };
        let (deposited, paid_back) = (raw(paid[0], i)?, raw(paid[1], i)?);
        let (withdrawn, borrowed) = (raw(outs[0], o)?, raw(outs[1], o)?);
        let moves = [
            (deposited, limits[i].deposit, limits[i].least),
            (paid_back, limits[i].pay_back, limits[i].least),
            (withdrawn, limits[o].withdraw, limits[o].least),
            (borrowed, limits[o].borrow, limits[o].least),
        ];
        let allowed = |(amount, most, least)| amount == 0 || (least..=most).contains(&amount);
        let out = withdrawn.checked_add(borrowed)?;
        (out > 0 && moves.into_iter().all(allowed)).then_some(out)
    }

    /// What reaches the reserves of an input, once the protocol took its part of the fee.
    fn after_cut(&self, part: u128) -> u128 {
        let left = u128::from(CUT_UNIT - self.state.cut * self.state.fee);
        // Inputs have at most 96 bits.
        part * left / u128::from(CUT_UNIT)
    }

    /// What each half gets of an input, so that both end at the same price.
    fn split(&self, amount: u128, i: usize) -> Option<[u128; 2]> {
        let (deposits, debts) = match self.halves {
            [Some(deposits), Some(debts)] => (deposits, debts),
            [Some(_), None] => return Some([amount, 0]),
            [None, Some(_)] => return Some([0, amount]),
            [None, None] => return None,
        };
        let [a, b] = [deposits, debts].map(|h| U256::from(h.reserves.imaginary[i]));
        let ahead = (b + U256::from(amount)).checked_mul(deposits.root)?;
        let behind = a.checked_mul(debts.root)?;
        let first = ahead
            .saturating_sub(behind)
            .checked_div(deposits.root + debts.root)?;
        let first = u128::try_from(first).unwrap_or(u128::MAX).min(amount);
        Some([first, amount - first])
    }

    /// What one half pays for `part`, all in the contract's units.
    fn half_out(&self, half: &Half, part: u128, zero_for_one: bool) -> Option<u128> {
        let (i, o) = sides(zero_for_one);
        let Reserves { real, imaginary } = half.reserves;
        let kept = part * u128::from(FEE_UNIT - self.state.fee) / u128::from(FEE_UNIT);
        let kept = U256::from(kept);
        let out = kept * U256::from(imaginary[o]) / (U256::from(imaginary[i]) + kept);
        let out = u128::try_from(out).ok()?;
        let after = U256::from(real[i].checked_add(part)?);
        let left = U256::from(real[o].checked_sub(out)?);
        let (unit, center) = (U256::from(PRICE_UNIT), self.state.center_price);
        let thinnest = U256::from(THINNEST);
        let floor = if zero_for_one {
            after.checked_mul(center)? / (unit * thinnest)
        } else {
            after * unit / center.checked_mul(thinnest)?
        };
        (left >= floor).then_some(out)
    }

    /// Whether a swap leaves the price close enough to the last one.
    fn near_last_price(
        &self,
        paid: [u128; 2],
        outs: [u128; 2],
        zero_for_one: bool,
    ) -> Option<bool> {
        let (i, o) = sides(zero_for_one);
        // The half that did more of the swap tells the price.
        let main = usize::from(paid[0] <= paid[1]);
        let imaginary = self.halves[main]?.reserves.imaginary;
        let bought = U256::from(imaginary[o].checked_sub(outs[main])?);
        let sold = U256::from(imaginary[i]) + U256::from(paid[main]);
        let (one, zero) = if zero_for_one {
            (bought, sold)
        } else {
            (sold, bought)
        };
        let price = (one * U256::from(PRICE_UNIT)).checked_div(zero)?;
        let unit = U256::from(MOVE_UNIT);
        let ratio = self
            .state
            .last_price
            .checked_mul(unit)?
            .checked_div(price)?;
        Some(ratio.abs_diff(unit) <= U256::from(MAX_MOVE))
    }

    /// Finds the least and the most that can be sold one way.
    fn measure(&self, zero_for_one: bool) -> Reach {
        let (i, _) = sides(zero_for_one);
        let (num, den) = self.state.scale[i];
        let raw = |units: u128| {
            let raw = (U256::from(units) * U256::from(den)).div_ceil(U256::from(num));
            u128::try_from(raw).unwrap_or(u128::MAX)
        };
        let fits = |amount: &u128| self.quote(*amount, zero_for_one).is_some();
        let least = raw(MIN_IN).max(MIN_RAW).max(self.state.limits[i].least);
        // The least output can ask for more.
        let mut tries = (0..64).map_while(|n| least.checked_mul(1 << n));
        let Some(min_in) = tries.find(fits) else {
            return Reach::default();
        };
        let depth = self.halves.iter().flatten();
        let depth = depth.fold(0u128, |sum, h| sum.saturating_add(h.reserves.imaginary[i]));
        let (mut low, mut high) = (min_in, raw(depth / 2).saturating_add(1));
        while high > low && high - low > (low >> 20).max(1) {
            let middle = low + (high - low) / 2;
            if fits(&middle) {
                low = middle;
            } else {
                high = middle;
            }
        }
        // Where the halves end up, going by all of their reserves.
        let sold = low as f64 * num as f64 / den as f64 * self.keep();
        let (input, product) = self.combined(zero_for_one);
        let rate = self.keep() * product / (input + sold).powi(2) * self.unit(zero_for_one);
        Reach {
            min_in,
            max_in: low,
            rate,
        }
    }

    /// Share of the input left after the fee.
    fn keep(&self) -> f64 {
        1.0 - f64::from(self.state.fee) / f64::from(FEE_UNIT)
    }

    /// Turns a rate in the contract's units into one in the tokens' own.
    fn unit(&self, zero_for_one: bool) -> f64 {
        let (i, o) = sides(zero_for_one);
        let scale = |t: usize| self.state.scale[t].0 as f64 / self.state.scale[t].1 as f64;
        scale(i) / scale(o)
    }

    /// Both halves as one constant-product pool: they always end at one price. Its reserve of the
    /// token sold, and the product of both reserves.
    fn combined(&self, zero_for_one: bool) -> (f64, f64) {
        let (i, o) = sides(zero_for_one);
        let halves = self.halves.iter().flatten();
        let (input, root) = halves.fold((0.0, 0.0), |(input, root), h| {
            let [a, b] = [i, o].map(|t| h.reserves.imaginary[t] as f64);
            (input + a, root + (a * b).sqrt())
        });
        (input, root * root)
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        if self.max_in(zero_for_one) == 0 {
            return 0.0;
        }
        let (i, o) = sides(zero_for_one);
        let halves = self.halves.iter().flatten();
        let best = halves
            .map(|h| h.reserves.imaginary[o] as f64 / h.reserves.imaginary[i] as f64)
            .fold(0.0, f64::max);
        best * self.keep() * self.unit(zero_for_one)
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it.
    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool) -> Trade {
        let reach = self.reach[usize::from(!zero_for_one)];
        if reach.max_in == 0 {
            return Trade::default();
        }
        let (i, o) = sides(zero_for_one);
        let (num, den) = self.state.scale[i];
        let into = num as f64 / den as f64;
        let (keep, unit) = (self.keep(), self.unit(zero_for_one));
        let end = rate.max(reach.rate);
        let mut trade = Trade::default();
        for half in self.halves.iter().flatten() {
            let [a, b] = [i, o].map(|t| half.reserves.imaginary[t] as f64);
            let after = (keep * unit * a * b / end).sqrt();
            // Rounding can put the end of a trade of nothing just before its start.
            let kept = (after - a).max(0.0);
            if a > 0.0 && after >= a * (1.0 - 1e-9) {
                trade.input += kept / (keep * into);
                trade.output += kept * b / after * unit / into;
                trade.slope += after / (2.0 * keep * into);
            }
        }
        if rate < reach.rate {
            trade.slope = 0.0;
        }
        trade.input = trade.input.min(float_below(reach.max_in));
        trade
    }
}

/// Positions of the token sold and the token bought.
fn sides(zero_for_one: bool) -> (usize, usize) {
    if zero_for_one { (0, 1) } else { (1, 0) }
}

/// Square root, rounded down.
fn sqrt(n: U256) -> U256 {
    if n.is_zero() {
        return n;
    }
    // From above, each step gets closer until it would pass the root.
    let mut root = U256::from(1u8) << n.bit_len().div_ceil(2);
    loop {
        let next = (root + n / root) >> 1;
        if next >= root {
            return root;
        }
        root = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: Limits = Limits {
        deposit: u128::MAX,
        withdraw: u128::MAX,
        borrow: u128::MAX,
        pay_back: u128::MAX,
        least: 1,
    };

    /// The USDC/ETH pool at block 26703500 or so: both halves in use.
    fn both() -> FluidState {
        FluidState {
            deposits: Some(Reserves {
                real: [328_118_997_561_000_000, 219_391_802_601_226],
                imaginary: [3_174_197_577_257_705_701, 2_035_750_051_019_502],
            }),
            debts: Some(Reserves {
                real: [146_215_127_593_318_039, 97_764_549_657_166],
                imaginary: [1_414_473_847_686_701_450, 907_163_209_203_477],
            }),
            center_price: U256::from(638_196_802_216_134_814_203_904u128),
            last_price: U256::from(641_343_211_133_549_773_062_144u128),
            fee: 1_000,
            cut: 0,
            scale: [(1_000_000, 1), (1, 1_000_000)],
            limits: [WIDE; 2],
        }
    }

    #[test]
    fn square_roots_round_down() {
        for n in [
            1u128,
            2,
            3,
            4,
            15,
            16,
            17,
            1 << 90,
            (1 << 90) - 1,
            u128::MAX,
        ] {
            let root = sqrt(U256::from(n));
            assert!(root * root <= U256::from(n));
            assert!((root + U256::from(1u8)).pow(U256::from(2u8)) > U256::from(n));
        }
        assert_eq!(sqrt(U256::MAX), U256::from(u128::MAX));
    }

    #[test]
    fn search_and_quote_agree() {
        for state in [
            both(),
            FluidState {
                deposits: None,
                ..both()
            },
            FluidState {
                debts: None,
                ..both()
            },
        ] {
            let pool = FluidPool::new(state).unwrap();
            for zero_for_one in [true, false] {
                let max = pool.max_in(zero_for_one);
                assert!(max > 0 && pool.quote(max + max / 100_000, zero_for_one).is_none());
                let first = pool.rate(zero_for_one);
                for share in [1e-3, 0.03, 0.3, 0.9] {
                    // Selling a little more at the end of a trade earns the rate asked for.
                    let amount = (max as f64 * share) as u128;
                    let (mut low, mut high) = (0.0, first);
                    for _ in 0..200 {
                        let rate = (low + high) / 2.0;
                        if pool.trade_to(rate, zero_for_one).input > amount as f64 {
                            low = rate;
                        } else {
                            high = rate;
                        }
                    }
                    let trade = pool.trade_to(high, zero_for_one);
                    let out = pool.quote(amount, zero_for_one).unwrap() as f64;
                    assert!((trade.output / out - 1.0).abs() < 1e-5, "{trade:?} {out}");
                    let step = amount / 100;
                    let more = pool.quote(amount + step, zero_for_one).unwrap() as f64;
                    let paid = (more - out) / step as f64;
                    assert!((paid / high - 1.0).abs() < 1e-2, "{paid} {high}");
                }
                let all = pool.trade_to(first * 1e-6, zero_for_one);
                assert!(all.input <= max as f64 && all.input > max as f64 * 0.999);
                assert_eq!(all.slope, 0.0);
            }
        }
    }

    #[test]
    fn respects_what_the_lending_layer_allows() {
        let mut state = FluidState {
            deposits: None,
            ..both()
        };
        let free = FluidPool::new(state.clone()).unwrap();
        let amount = free.max_in(true) / 2;
        let out = free.quote(amount, true).unwrap();
        state.limits[1].borrow = out;
        let pool = FluidPool::new(state.clone()).unwrap();
        assert_eq!(pool.quote(amount, true), Some(out));
        assert_eq!(pool.quote(amount + amount / 1_000, true), None);
        assert!(pool.max_in(true).abs_diff(amount) <= amount / 100_000);
        state.limits[1].borrow = 0;
        let pool = FluidPool::new(state).unwrap();
        assert_eq!((pool.max_in(true), pool.rate(true)), (0, 0.0));
        assert!(pool.max_in(false) > 0);
    }
}
