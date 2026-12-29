//! Uniswap V3 and V4 exact-input quotes in O(log ticks), and swaps that need no rebuild.
//!
//! A swap is a run of steps, each ending at a tick. The input needed to go from one tick to the
//! next (amount in plus fee) and its output are fixed until someone adds or removes liquidity.
//! We store them as prefix sums over the whole loaded range, one table per direction. A quote
//! computes the step from the current price to the next tick, binary-searches how many whole
//! steps follow, and computes the last partial step.
//!
//! The tables do not depend on the current price, so a swap only moves the price and shares
//! the tables with the pool it came from.
//!
//! Pools also stop at the edge of each 256-tick bitmap word, even with no liquidity change
//! there. Amounts are rounded at every stop, so those stops are kept to stay exact.
//!
//! V4 without hooks swaps the same way. Only the fee differs, see [`v4_fees`].

use crate::{
    math::{
        div, div_up, float_below, mul, mul_div, mul_div_up, mul_shift, sqrt_price_at_tick,
        tick_at_sqrt_price,
    },
    route::Trade,
    wire,
};
use ruint::aliases::U256;
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    sync::{Arc, OnceLock},
};

const FEE_UNIT: u32 = 1_000_000;
const WORD: i32 = 256;
/// Gas to pass a tick that changes the liquidity, measured.
const TICK_GAS: u32 = 24_000;

/// Every stop in one direction, in travel order. `liquidity[i]` applies on the way to `end[i]`.
/// `cost[i + 1] - cost[i]` and `out[i + 1] - out[i]` cover the step from `end[i - 1]` to `end[i]`.
///
/// Stops within a stretch without liquidity are left out, but for the first and the last of all.
/// Nothing is rounded there, as nothing trades.
#[derive(Debug, Default)]
struct Table {
    end: Box<[Root]>,
    liquidity: Box<[u128]>,
    cost: Box<[u128]>,
    out: Box<[u128]>,
    /// How many of the stops before each one change the liquidity.
    ticks: Box<[u32]>,
    /// For [`Ranged::short`]: the largest sum of inputs that can end on this stop or one before.
    reach: Box<[u128]>,
    /// The stop before the first, if that and all before it are left out because amounts there have
    /// more than 128 bits. Prices up to there cannot be placed.
    start: Option<Root>,
    /// The stop after the last, and the liquidity on the way there, if getting to it takes amounts of
    /// more than 128 bits. A swap can still end before it.
    beyond: Option<(Root, u128)>,
}

/// One stop of a table being made: what was summed up to there.
#[derive(Clone, Copy)]
struct Stop {
    end: Root,
    liquidity: u128,
    cost: u128,
    out: u128,
    ticks: u32,
    reach: u128,
}

/// A square-root price without the digits that none has, the highest first, which is how they
/// compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Root([u64; 3]);

impl Root {
    /// `None` from 2^192 on, above all prices.
    fn new(price: U256) -> Option<Self> {
        let [a, b, c, none] = *price.as_limbs();
        (none == 0).then_some(Self([c, b, a]))
    }

    fn get(self) -> U256 {
        let [c, b, a] = self.0;
        U256::from_limbs([a, b, c, 0])
    }

    fn float<R: Rules>(self) -> f64 {
        let [c, b, a] = self.0.map(|digits| digits as f64);
        let digit = power(64);
        ((c * digit + b) * digit + a) * power(-R::DIGITS)
    }

    /// The nearest one below a price in floating point, or an end.
    fn below<R: Rules>(root: f64) -> Self {
        let scaled = root * power(R::DIGITS);
        if scaled < power(53) {
            return Self([0, 0, scaled as u64]);
        }
        if scaled >= power(192) {
            return Self([u64::MAX; 3]);
        }
        // Whole numbers of 53 bits, and by how much to shift them.
        let bits = scaled.to_bits();
        let (digits, by) = (bits << 12 >> 12 | 1 << 52, (bits >> 52) as usize - 1_075);
        let pair = u128::from(digits) << (by % 64);
        let (high, low) = ((pair >> 64) as u64, pair as u64);
        Self(match by / 64 {
            0 => [0, high, low],
            1 => [high, low, 0],
            _ => [low, 0, 0],
        })
    }
}

/// `2^n`.
const fn power(n: i32) -> f64 {
    f64::from_bits(((1_023 + n) as u64) << 52)
}

/// How an exchange moves the price of a pool with liquidity in ranges.
pub trait Rules: Copy + std::fmt::Debug + Send + Sync + 'static {
    /// The part of an input that is a fee.
    type Fee: Copy + std::fmt::Debug + PartialEq + Send + Sync;
    /// Binary digits of a square-root price after the point.
    const DIGITS: i32;
    /// Added to a tick, in spacings, to find its word of the bitmap.
    const BIAS: i32;
    /// Whether an input that is just enough to reach a stop can end before it. Where the next price
    /// is worked out first, and rounded, it can.
    const ROUNDS_BACK: bool;
    /// The largest input the contract can count.
    const MOST: u128;
    /// With [`Self::ROUNDS_BACK`]: the most that can be left at a stop, fee included, and not get a
    /// swap past it. Too much does no harm.
    fn absorbed(_stop: U256, _liquidity: u128, _fee: Self::Fee, _down: bool) -> u128 {
        0
    }

    /// Whether less than all of an input is a fee.
    fn sane(fee: Self::Fee) -> bool;
    /// What is left after the fee, as a share.
    fn keep(fee: Self::Fee) -> f64;
    fn price_at(tick: i32) -> Option<U256>;
    /// The highest tick whose price is not above this one.
    fn tick_at(price: U256) -> i32;
    /// `(input including fee, output)` for moving the price all the way to `end`.
    fn full_step(
        price: U256,
        end: U256,
        liquidity: u128,
        fee: Self::Fee,
        down: bool,
    ) -> Option<(u128, u128)>;
    /// `(output, new price)` of a step that runs out of input before its end price.
    fn partial_step(
        price: U256,
        liquidity: u128,
        left: u128,
        fee: Self::Fee,
        down: bool,
    ) -> Option<(u128, U256)>;
}

/// Uniswap V3 and V4, and those that copied them.
#[derive(Clone, Copy, Debug)]
pub struct Uniswap;

#[derive(Debug)]
struct Tables<R: Rules> {
    fees: [R::Fee; 2],
    ticks: Arc<Ticks>,
    down: Table,
    up: Table,
}

/// Fee in millionths for selling token0 and for selling token1. V3 charges the same both ways.
pub type Fees = [u32; 2];

/// What a V4 pool charges in all. `protocol` is the pool's packed protocol fee: 12 bits for
/// selling token0, then 12 for token1. It is taken first, and the pool's own fee from the rest.
pub fn v4_fees(pool: u32, protocol: u32) -> Fees {
    [protocol & 0xfff, protocol >> 12 & 0xfff].map(|protocol| {
        let both = u64::from(protocol) * u64::from(pool) / u64::from(FEE_UNIT);
        protocol + pool - both as u32
    })
}

/// Input and output to reach the next stop from the current price. `None` if there is none, or
/// when they exceed 128 bits: no quote gets there, but one can end before it.
type Step = Option<(u128, u128)>;

/// The next stop in one direction. `step` is worked out when first asked for: after a swap or a new
/// price, most callers use one direction or neither.
#[derive(Clone, Debug)]
struct Next {
    index: usize,
    step: OnceLock<PackedStep>,
}

/// A [`Step`] in halves, which pack closer than whole numbers. All ones for `None`: no step has
/// amounts that large.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedStep([u64; 4]);

impl PackedStep {
    const NONE: Self = Self([u64::MAX; 4]);

    fn new(step: Step) -> Self {
        step.map_or(Self::NONE, |(input, output)| {
            Self([
                input as u64,
                (input >> 64) as u64,
                output as u64,
                (output >> 64) as u64,
            ])
        })
    }

    fn get(self) -> Step {
        let [a, b, c, d] = self.0.map(u128::from);
        (self != Self::NONE).then_some((b << 64 | a, d << 64 | c))
    }
}

impl Next {
    fn new(index: usize) -> Self {
        Self {
            index,
            step: OnceLock::new(),
        }
    }
}

/// A Uniswap V3 or V4 pool.
pub type V3Pool = Ranged<Uniswap>;
/// Its state as read from storage.
pub type V3State = RangedState<Uniswap>;

/// A pool at one price. Cloning and swapping share the tables.
#[derive(Clone, Debug)]
pub struct Ranged<R: Rules> {
    tables: Arc<Tables<R>>,
    sqrt_price: U256,
    down: Next,
    up: Next,
}

/// Where the liquidity of a pool changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticks {
    pub spacing: i32,
    /// The ticks loaded: outside of `[lo, hi]` nothing is known.
    pub lo: i32,
    pub hi: i32,
    /// The initialized ticks there, ascending, with their `liquidityNet`.
    #[serde(with = "wire")]
    pub list: Vec<(i32, i128)>,
}

/// Pool state as read from storage.
#[derive(Clone, Debug)]
pub struct RangedState<R: Rules> {
    pub sqrt_price: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub fees: [R::Fee; 2],
    pub ticks: Arc<Ticks>,
}

/// Where an exact input runs out: `done` steps completed, the last one exactly or not.
struct Landing {
    done: usize,
    left: u128,
    out: u128,
    /// Whether nobody knows if what is left gets to the next stop.
    open: bool,
}

/// Part of a pool with the same liquidity all along, for the route search. Prices are square
/// roots.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stretch {
    low: f64,
    high: f64,
    /// Where the swap enters it.
    from: f64,
    from_inverse: f64,
    /// What the swap takes and gives up to there.
    input: f64,
    output: f64,
    liquidity: f64,
    /// All the pool can take.
    most: f64,
    gas: u32,
}

impl<R: Rules> Ranged<R> {
    /// `None` if the state is inconsistent.
    pub fn new(s: &RangedState<R>) -> Option<Self> {
        if s.ticks.spacing <= 0 || !s.fees.iter().all(|fee| R::sane(*fee)) || s.sqrt_price.is_zero()
        {
            return None;
        }
        if s.tick < s.ticks.lo || s.tick > s.ticks.hi {
            return None;
        }
        // Ticks beyond those with a price could overflow on the way to their words.
        R::price_at(s.ticks.lo).and(R::price_at(s.ticks.hi))?;
        let (down, down_index) = Table::build::<R>(s, true)?;
        let (up, up_index) = Table::build::<R>(s, false)?;
        let pool = Self {
            tables: Arc::new(Tables {
                fees: s.fees,
                ticks: Arc::clone(&s.ticks),
                down,
                up,
            }),
            sqrt_price: s.sqrt_price,
            down: Next::new(down_index),
            up: Next::new(up_index),
        };
        Some(pool.prepared())
    }

    /// Works out both next steps now, rather than in the first quotes.
    pub fn prepared(self) -> Self {
        self.side(true);
        self.side(false);
        self
    }

    /// The same pool at a price read from the chain, sharing the tables. `None` if the price is
    /// outside them or `liquidity` disagrees with them: the pool has to be loaded again.
    pub fn moved_to(&self, sqrt_price: U256, tick: i32, liquidity: u128) -> Option<Self> {
        let (downs, ups) = (&*self.tables.down.end, &*self.tables.up.end);
        let here = Root::new(sqrt_price)?;
        // Most swaps end before the next stop, so the place of the last price often still holds.
        let mut down = place(downs, self.down.index, |stop| *stop > here);
        let mut up = place(ups, self.up.index, |stop| *stop <= here);
        // The price of a stop is also that of a swap down to it, which has crossed it. The tick
        // tells the two apart.
        let on = |stops: &[Root], i: usize| stops.get(i) == Some(&here);
        if on(downs, down) || up.checked_sub(1).is_some_and(|i| on(ups, i)) {
            let at = Root::new(R::price_at(tick)?)?;
            down = downs.partition_point(|stop| *stop > at);
            up = ups.partition_point(|stop| *stop <= at);
        }
        // Before the first stop of a table, stops may be missing.
        let known = |t: &Table, index: usize, down: bool| {
            index > 0 || t.start.is_some() && t.reaches(here, down)
        };
        if !known(&self.tables.down, down, true) || !known(&self.tables.up, up, false) {
            return None;
        }
        let pool = Self {
            tables: Arc::clone(&self.tables),
            sqrt_price,
            down: Next::new(down),
            up: Next::new(up),
        };
        let agrees = |t: &Table, i: usize| t.step(i).is_some_and(|(_, there)| there == liquidity);
        (agrees(&self.tables.down, down) && agrees(&self.tables.up, up)).then_some(pool)
    }

    /// The same pool charging other fees. Costs a step per tick, but no reads. `None` if that
    /// takes the amounts beyond 128 bits: the pool has to be loaded again.
    pub fn with_fees(&self, fees: [R::Fee; 2]) -> Option<Self> {
        if !fees.iter().all(|fee| R::sane(*fee)) {
            return None;
        }
        let pool = Self {
            tables: Arc::new(Tables {
                fees,
                ticks: Arc::clone(&self.tables.ticks),
                down: self.tables.down.with_fee::<R>(fees[0], true)?,
                up: self.tables.up.with_fee::<R>(fees[1], false)?,
            }),
            sqrt_price: self.sqrt_price,
            down: Next::new(self.down.index),
            up: Next::new(self.up.index),
        };
        Some(pool.prepared())
    }

    #[inline]
    fn side(&self, zero_for_one: bool) -> (&Table, usize, Step) {
        let (t, next) = if zero_for_one {
            (&self.tables.down, &self.down)
        } else {
            (&self.tables.up, &self.up)
        };
        let step = || {
            let (end, liquidity) = t.step(next.index)?;
            R::full_step(
                self.sqrt_price,
                end.get(),
                liquidity,
                self.fee(zero_for_one),
                zero_for_one,
            )
        };
        let step = next.step.get_or_init(|| PackedStep::new(step()));
        (t, next.index, step.get())
    }

    pub fn sqrt_price(&self) -> U256 {
        self.sqrt_price
    }

    /// The ticks it was made from.
    pub fn ticks(&self) -> &Arc<Ticks> {
        &self.tables.ticks
    }

    /// The current tick. A swap down to a tick's price has crossed it, and is below it.
    pub fn tick(&self) -> i32 {
        let tick = R::tick_at(self.sqrt_price);
        let up = self.tables.up.end.get(self.up.index);
        let before = self.down.index.checked_sub(1);
        let down = before.and_then(|before| self.tables.down.end.get(before));
        let here = Root::new(self.sqrt_price);
        tick - i32::from([up, down].iter().any(|stop| stop.copied() == here))
    }

    /// Liquidity in range at the current price.
    pub fn liquidity(&self) -> Option<u128> {
        let down = self.tables.down.step(self.down.index);
        let next = down.or_else(|| self.tables.up.step(self.up.index));
        next.map(|(_, liquidity)| liquidity)
    }

    /// Largest input this pool can quote from the ticks it was given, or one less.
    pub fn max_in(&self, zero_for_one: bool) -> u128 {
        let (t, index, step) = self.side(zero_for_one);
        if t.step(index).is_none() {
            return 0;
        }
        // What it takes to pass all stops, if that and what it gives can be counted.
        let whole = || {
            let (cost, out) = step.filter(|_| t.beyond.is_none())?;
            let rest = |sums: &[u128]| sums.last()?.checked_sub(*sums.get(index + 1)?);
            out.checked_add(rest(&t.out)?)?;
            cost.checked_add(rest(&t.cost)?)
        };
        if let Some(whole) = whole() {
            return whole.saturating_sub(1).min(R::MOST);
        }
        // Otherwise only trying tells how far a swap gets.
        let fits = |amount: u128| self.quote(amount, zero_for_one).is_some();
        let (mut good, mut bad) = (0, R::MOST);
        while bad - good > 1 {
            let middle = good + (bad - good) / 2;
            *if fits(middle) { &mut good } else { &mut bad } = middle;
        }
        good
    }

    /// Inputs that end exactly on each stop ahead, nearest first.
    pub fn stop_costs(&self, zero_for_one: bool) -> Vec<u128> {
        let (t, index, step) = self.side(zero_for_one);
        let (Some((first, _)), Some(base)) = (step, t.cost.get(index + 1)) else {
            return Vec::new();
        };
        t.cost
            .iter()
            .skip(index + 1)
            .filter_map(|c| first.checked_add(c - base).filter(|c| *c <= R::MOST))
            .collect()
    }

    #[inline]
    fn land(&self, amount_in: u128, zero_for_one: bool) -> Option<Landing> {
        if amount_in > R::MOST {
            return None;
        }
        let (t, index, step) = self.side(zero_for_one);
        let Some((first_cost, first_out)) = step else {
            // Too much to get to the next stop, if there is one.
            return t.step(index).map(|_| Landing {
                done: index,
                left: amount_in,
                out: 0,
                open: true,
            });
        };
        if amount_in < first_cost {
            return Some(Landing {
                done: index,
                left: amount_in,
                out: 0,
                open: false,
            });
        }
        let base = index + 1;
        let rest = amount_in - first_cost;
        let Some(target) = rest.checked_add(*t.cost.get(base)?) else {
            return self.land_far(rest, first_out, zero_for_one);
        };
        // First entry >= target. Equal means the input runs out exactly there.
        let at = base + t.cost.get(base..)?.partition_point(|c| *c < target);
        let Some(cost) = t.cost.get(at) else {
            return self.land_far(rest, first_out, zero_for_one);
        };
        let done = if *cost == target { at } else { at - 1 };
        Some(Landing {
            done,
            left: target - t.cost.get(done)?,
            out: (t.out.get(done)? - t.out.get(base)?).checked_add(first_out)?,
            open: false,
        })
    }

    /// The same past the next stop, where the sums from the start of the table are too large or end.
    #[cold]
    fn land_far(&self, rest: u128, first_out: u128, zero_for_one: bool) -> Option<Landing> {
        let (t, index, _) = self.side(zero_for_one);
        let base = index + 1;
        let ahead = t.cost.get(base..)?;
        let from = *ahead.first()?;
        let at = ahead.partition_point(|cost| *cost - from < rest);
        let done = match ahead.get(at) {
            Some(cost) if *cost - from == rest => base + at,
            Some(_) => base + at - 1,
            None => {
                t.beyond?;
                base + at - 1
            }
        };
        Some(Landing {
            done,
            left: rest - (t.cost.get(done)? - from),
            out: (t.out.get(done)? - t.out.get(base)?).checked_add(first_out)?,
            open: done == t.end.len(),
        })
    }

    /// `(output, price after, steps completed)` once `land` has found where the input runs out.
    #[inline]
    fn finish(&self, l: &Landing, zero_for_one: bool) -> Option<(u128, U256, usize)> {
        let (t, index) = if zero_for_one {
            (&self.tables.down, self.down.index)
        } else {
            (&self.tables.up, self.up.index)
        };
        if R::ROUNDS_BACK
            && l.done > index
            && let Some(short) = self.short(l, zero_for_one)
        {
            return Some(short);
        }
        let price = if l.done == index {
            self.sqrt_price
        } else {
            t.end.get(l.done - 1)?.get()
        };
        if l.left == 0 {
            return Some((l.out, price, l.done));
        }
        let fee = self.fee(zero_for_one);
        if l.open {
            return self.finish_open(l, price, zero_for_one);
        }
        let liquidity = *t.liquidity.get(l.done)?;
        let (out, price) = R::partial_step(price, liquidity, l.left, fee, zero_for_one)?;
        Some((l.out.checked_add(out)?, price, l.done))
    }

    /// The last step where the amounts to its stop are too much to count. They can still end the swap,
    /// or not: then nobody knows what comes after.
    #[cold]
    fn finish_open(
        &self,
        l: &Landing,
        price: U256,
        zero_for_one: bool,
    ) -> Option<(u128, U256, usize)> {
        let (t, _, _) = self.side(zero_for_one);
        let (end, liquidity) = t.step(l.done)?;
        let fee = self.fee(zero_for_one);
        let (out, price) = R::partial_step(price, liquidity, l.left, fee, zero_for_one)?;
        let end = end.get();
        let short = price != end && !passes(price, end, zero_for_one);
        Some((l.out.checked_add(out).filter(|_| short)?, price, l.done))
    }

    /// Where a swap ends that stays at a stop instead of passing it: its next price is worked out
    /// first, and rounding can put that back on the stop, whatever is left. `None` if it passes all.
    fn short(&self, l: &Landing, zero_for_one: bool) -> Option<(u128, U256, usize)> {
        let (t, index, step) = self.side(zero_for_one);
        // What went in and came out up to each stop, and what is left there, as the table counts.
        let spent = |at: usize| t.cost.get(at + 1).copied();
        let paid = t.cost.get(l.done)?.checked_add(l.left)?;
        let mut found = None;
        // Nearly always the first look is the last.
        for last in (index..l.done).rev() {
            if *t.reach.get(last)? < paid {
                break;
            }
            let from = if last == index {
                self.sqrt_price
            } else {
                t.end.get(last - 1)?.get()
            };
            let end = t.end.get(last)?.get();
            let (cost, out) = if last == index {
                step?
            } else {
                (
                    spent(last)?.checked_sub(*t.cost.get(last)?)?,
                    t.out.get(last + 1)?.checked_sub(*t.out.get(last)?)?,
                )
            };
            let left = paid.checked_sub(spent(last)?)?.checked_add(cost)?;
            let fee = self.fee(zero_for_one);
            let ended = R::partial_step(from, *t.liquidity.get(last)?, left, fee, zero_for_one);
            let Some((real, price)) = ended else { continue };
            if passes(price, end, zero_for_one) {
                continue;
            }
            // What came out before this step.
            let after = t.out.get(l.done)?.checked_sub(*t.out.get(last + 1)?)?;
            let before = l.out.checked_sub(after)?.checked_sub(out)?;
            let done = last + usize::from(price == end);
            found = Some((before.checked_add(real)?, price, done));
        }
        found
    }

    /// Gas that a swap of this size takes beyond the smallest one.
    pub fn gas(&self, amount_in: u128, zero_for_one: bool) -> u32 {
        let (t, index, _) = self.side(zero_for_one);
        self.land(amount_in, zero_for_one)
            .map_or(0, |l| t.gas(index, l.done))
    }

    /// Output for an exact input. `None` past the loaded ticks.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        Some(
            self.finish(&self.land(amount_in, zero_for_one)?, zero_for_one)?
                .0,
        )
    }

    /// Output for an exact input, and the pool after that swap. Shares the tables.
    pub fn swap(&self, amount_in: u128, zero_for_one: bool) -> Option<(u128, Self)> {
        let l = self.land(amount_in, zero_for_one)?;
        let (out, price, done) = self.finish(&l, zero_for_one)?;
        let index = if zero_for_one { &self.down } else { &self.up }.index;
        if price == self.sqrt_price && done == index {
            return Some((out, self.clone())); // Too small to move the price.
        }
        // Turning back, the next stop may be the one just crossed: a step of zero length that
        // restores its liquidity.
        let at = Root::new(price)?;
        let (down, up) = if zero_for_one {
            (done, self.tables.up.end.partition_point(|p| *p < at))
        } else {
            (self.tables.down.end.partition_point(|p| *p > at), done)
        };
        // Turning back must not start before the first stop that is known.
        if down == 0 && !self.tables.down.reaches(at, true)
            || up == 0 && !self.tables.up.reaches(at, false)
        {
            return None;
        }
        let pool = Self {
            tables: Arc::clone(&self.tables),
            sqrt_price: price,
            down: Next::new(down),
            up: Next::new(up),
        };
        Some((out, pool))
    }

    pub fn fees(&self) -> [R::Fee; 2] {
        self.tables.fees
    }

    fn fee(&self, zero_for_one: bool) -> R::Fee {
        self.tables.fees[usize::from(!zero_for_one)]
    }

    fn keep(&self, zero_for_one: bool) -> f64 {
        R::keep(self.fee(zero_for_one))
    }

    /// Approximate output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        let price = root::<R>(self.sqrt_price).powi(2);
        self.keep(zero_for_one) * if zero_for_one { price } else { 1.0 / price }
    }

    /// Approximate trade that brings that rate down to `rate`, which must not be above it, or
    /// to the end of the loaded ticks. `near` is what the last call left there, or the default:
    /// calls that end between the same two stops skip looking for them.
    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool, near: &Cell<Stretch>) -> Trade {
        let keep = self.keep(zero_for_one);
        let target = if zero_for_one {
            (rate / keep).sqrt()
        } else {
            (keep / rate).sqrt()
        };
        let mut s = near.get();
        if !(s.low < target && target <= s.high) {
            s = self.stretch(target, zero_for_one);
            near.set(s);
        }
        let (zero, one) = (
            s.liquidity * (1.0 / target - s.from_inverse).abs(),
            s.liquidity * (target - s.from).abs(),
        );
        let (input, output, steep) = if zero_for_one {
            (zero, one, 1.0 / target)
        } else {
            (one, zero, target)
        };
        Trade {
            input: (s.input + input / keep).min(s.most),
            output: s.output + output,
            slope: s.liquidity * steep / (2.0 * keep),
            gas: s.gas,
        }
    }

    /// The stretch in which a swap down to the square-root price `target` ends.
    fn stretch(&self, target: f64, zero_for_one: bool) -> Stretch {
        let (t, index, step) = self.side(zero_for_one);
        // Stops passed on the way.
        let limit = Root::below::<R>(target);
        let passed = if zero_for_one {
            t.end.partition_point(|stop| *stop >= limit)
        } else {
            t.end.partition_point(|stop| *stop < limit)
        }
        .max(index);
        let (from, input, output) = if passed == index {
            (root::<R>(self.sqrt_price), 0.0, 0.0)
        } else {
            let Some((cost, out)) = step else {
                return Stretch::default();
            };
            (
                t.end[passed - 1].float::<R>(),
                cost as f64 + (t.cost[passed] - t.cost[index + 1]) as f64,
                out as f64 + (t.out[passed] - t.out[index + 1]) as f64,
            )
        };
        let before = passed.checked_sub(1).map(|i| t.end[i].float::<R>());
        let ahead = t.step(passed);
        let next = ahead.map(|(stop, _)| stop.float::<R>());
        let (low, high) = if zero_for_one {
            (next.unwrap_or(0.0), before.unwrap_or(f64::INFINITY))
        } else {
            (before.unwrap_or(0.0), next.unwrap_or(f64::INFINITY))
        };
        Stretch {
            low,
            high,
            from,
            from_inverse: 1.0 / from,
            input,
            output,
            liquidity: ahead.map_or(0.0, |(_, liquidity)| liquidity as f64),
            most: float_below(self.max_in(zero_for_one)),
            gas: t.gas(index, passed),
        }
    }

    /// The same quote by walking every step from the ticks, as the contract does, without the
    /// tables. Reference for tests and benchmarks.
    pub fn quote_by_walking(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        if amount_in > R::MOST {
            return None;
        }
        let fee = self.fee(zero_for_one);
        let (tick, mut within) = (self.tick(), self.liquidity()?);
        let (mut price, mut left, mut out) = (self.sqrt_price, amount_in, 0u128);
        let ahead = |stop: &(i32, i128)| (stop.0 <= tick) == zero_for_one;
        for (stop, net) in stops::<R>(&self.tables.ticks, zero_for_one)
            .into_iter()
            .filter(ahead)
        {
            let (end, liquidity) = (&R::price_at(stop)?, &within);
            let Some((cost, step_out)) = R::full_step(price, *end, *liquidity, fee, zero_for_one)
            else {
                let (last, next) = R::partial_step(price, *liquidity, left, fee, zero_for_one)?;
                let short = next != *end && !passes(next, *end, zero_for_one);
                return out.checked_add(last).filter(|_| short);
            };
            let ends = if R::ROUNDS_BACK {
                let next = R::partial_step(price, *liquidity, left, fee, zero_for_one);
                next.filter(|(_, next)| !passes(*next, *end, zero_for_one))
            } else {
                None
            };
            if let Some((step_out, _)) = ends {
                return out.checked_add(step_out);
            }
            if cost > left {
                return out
                    .checked_add(R::partial_step(price, *liquidity, left, fee, zero_for_one)?.0);
            }
            left -= cost;
            out = out.checked_add(step_out)?;
            price = *end;
            if left == 0 {
                return Some(out);
            }
            let net = if zero_for_one {
                net.checked_neg()?
            } else {
                net
            };
            within = within.checked_add_signed(net)?;
        }
        None
    }
}

/// How many of the first stops are `before` a price, given that all others are not. `guess` is
/// looked at first.
fn place(stops: &[Root], guess: usize, before: impl Fn(&Root) -> bool) -> usize {
    let holds = guess
        .checked_sub(1)
        .is_none_or(|i| stops.get(i).is_some_and(&before))
        && !stops.get(guess).is_some_and(&before);
    if holds {
        guess
    } else {
        stops.partition_point(before)
    }
}

/// Whether a price is past a stop.
fn passes(price: U256, stop: U256, down: bool) -> bool {
    if down { price < stop } else { price > stop }
}

/// Where swaps stop one way, in travel order: ticks with their net liquidity, and word edges.
fn stops<R: Rules>(ticks: &Ticks, down: bool) -> Vec<(i32, i128)> {
    // Word edges: the lowest tick of a word going down, the highest going up.
    let edge = if down { 0 } else { WORD - 1 };
    let Ticks {
        spacing,
        lo,
        hi,
        ref list,
    } = *ticks;
    let loaded = |t: i32| t >= lo && t <= hi;
    let [first_word, last_word] =
        [lo, hi].map(|tick| (tick.div_euclid(spacing) + R::BIAS).div_euclid(WORD));
    let mut stops: Vec<(i32, i128)> = list.iter().copied().filter(|(t, _)| loaded(*t)).collect();
    for word in first_word..=last_word {
        // The edges of a word can lie past the last tick.
        let Some(t) = (word * WORD + edge - R::BIAS).checked_mul(spacing) else {
            continue;
        };
        if loaded(t) && list.binary_search_by_key(&t, |(t, _)| *t).is_err() {
            stops.push((t, 0));
        }
    }
    stops.sort_unstable_by_key(|(t, _)| if down { -*t } else { *t });
    stops
}

impl Table {
    /// The table, and the index of the next stop from the current tick.
    fn build<R: Rules>(s: &RangedState<R>, down: bool) -> Option<(Self, usize)> {
        let stops = stops::<R>(&s.ticks, down);

        // Liquidity where the table starts: undo every tick between there and here. Summed
        // first, because undoing them one by one can pass below zero on a valid pool.
        let mut undone = 0i128;
        for (tick, net) in &stops {
            if down && *tick > s.tick {
                undone = undone.checked_add(*net)?;
            } else if !down && *tick <= s.tick {
                undone = undone.checked_sub(*net)?;
            }
        }
        let mut liquidity = s.liquidity.checked_add_signed(undone)?;

        let mut table: Vec<Stop> = Vec::with_capacity(stops.len());
        let mut index = None;
        let mut price = None;
        let mut ticks = 0;
        let mut start = None;
        let mut beyond = None;
        let last = stops.len().saturating_sub(1);
        for (i, (tick, net)) in stops.into_iter().enumerate() {
            let ahead = if down { tick <= s.tick } else { tick > s.tick };
            if ahead && index.is_none() {
                index = Some(table.len());
            }
            if net == 0 && liquidity == 0 && !table.is_empty() && i != last {
                continue;
            }
            let end = R::price_at(tick)?;
            // The first stop has no step before it.
            let step = price.map_or(Some((0, 0)), |p| {
                R::full_step(p, end, liquidity, s.fees[usize::from(!down)], down)
            });
            let add = |table: &[Stop]| {
                let before = table.last().map_or((0, 0), |stop| (stop.cost, stop.out));
                let (cost, out) = step?;
                Some((before.0.checked_add(cost)?, before.1.checked_add(out)?))
            };
            let mut sums = add(&table);
            // It can be what lies behind us that makes the sums too large. Then they start here.
            if sums.is_none()
                && step.is_some()
                && let Some(i @ 1..) = index.filter(|i| *i < table.len())
            {
                start = Some(table[i - 1].end);
                table.drain(..i);
                index = Some(0);
                let (cost, out) = (table[0].cost, table[0].out);
                for stop in &mut table {
                    stop.cost -= cost;
                    stop.out -= out;
                    stop.reach = stop.reach.saturating_sub(cost);
                }
                sums = add(&table);
            }
            let (cost, out) = match (sums, index) {
                (Some(sums), _) => sums,
                // Amounts beyond 128 bits. Ahead: end the table. Behind us, or on the way we are on:
                // start it again here. We may be past most of that way, so what is left of it is
                // worked out from the price.
                (None, Some(i)) if i < table.len() => {
                    beyond = Some((Root::new(end)?, liquidity));
                    break;
                }
                (None, _) => {
                    table.clear();
                    index = index.map(|_| 0);
                    start = price.and_then(Root::new);
                    (0, 0)
                }
            };
            let mut reach = 0;
            if R::ROUNDS_BACK {
                let absorbed = R::absorbed(end, liquidity, s.fees[usize::from(!down)], down);
                let before = table.last().map_or(0, |before| before.reach);
                reach = cost.saturating_add(absorbed).max(before);
            }
            table.push(Stop {
                end: Root::new(end)?,
                liquidity,
                cost,
                out,
                ticks,
                reach,
            });
            ticks += u32::from(net != 0);
            price = Some(end);
            liquidity =
                liquidity.checked_add_signed(if down { net.checked_neg()? } else { net })?;
        }
        let index = index.unwrap_or(table.len());
        // Sums start at nothing.
        let sums = |sum: fn(&Stop) -> u128| [0].into_iter().chain(table.iter().map(sum)).collect();
        let t = Self {
            cost: sums(|stop| stop.cost),
            out: sums(|stop| stop.out),
            end: table.iter().map(|stop| stop.end).collect(),
            liquidity: table.iter().map(|stop| stop.liquidity).collect(),
            ticks: table.iter().map(|stop| stop.ticks).collect(),
            reach: match R::ROUNDS_BACK {
                true => table.iter().map(|stop| stop.reach).collect(),
                false => Box::default(),
            },
            start,
            beyond,
        };
        Some((t, index))
    }

    /// A stop and the liquidity on the way to it.
    fn step(&self, index: usize) -> Option<(Root, u128)> {
        let there = self.end.get(index).zip(self.liquidity.get(index));
        there
            .map(|(end, liquidity)| (*end, *liquidity))
            .or_else(|| self.beyond.filter(|_| index == self.end.len()))
    }

    /// Whether a price is past all that was left out of the table.
    fn reaches(&self, at: Root, down: bool) -> bool {
        self.start
            .is_none_or(|start| if down { at < start } else { at > start })
    }

    /// What passing the stops from one up to another costs.
    fn gas(&self, from: usize, to: usize) -> u32 {
        let ticks = |at: usize| {
            // On the way to the stop beyond, the last one has been passed too.
            let last = || {
                let changes = self.beyond.map(|(_, there)| there) != self.liquidity.last().copied();
                Some(self.ticks.last()? + u32::from(self.beyond.is_some() && changes))
            };
            self.ticks.get(at).copied().or_else(last)
        };
        let passed = ticks(to).zip(ticks(from));
        passed.map_or(0, |(to, from)| {
            to.saturating_sub(from).saturating_mul(TICK_GAS)
        })
    }

    fn with_fee<R: Rules>(&self, fee: R::Fee, down: bool) -> Option<Self> {
        let mut cost = vec![0u128; self.cost.len().min(2)];
        for (ends, liquidity) in self.end.windows(2).zip(self.liquidity.get(1..)?) {
            let (step, _) = R::full_step(ends[0].get(), ends[1].get(), *liquidity, fee, down)?;
            cost.push(cost.last()?.checked_add(step)?);
        }
        let mut reach: Vec<u128> = Vec::new();
        if R::ROUNDS_BACK {
            let stops = self.end.iter().zip(&self.liquidity);
            for ((end, liquidity), cost) in stops.zip(cost.iter().skip(1)) {
                let absorbed = R::absorbed(end.get(), *liquidity, fee, down);
                let last = reach.last().copied().unwrap_or(0);
                reach.push(cost.saturating_add(absorbed).max(last));
            }
        }
        Some(Self {
            end: self.end.clone(),
            liquidity: self.liquidity.clone(),
            cost: cost.into(),
            out: self.out.clone(),
            ticks: self.ticks.clone(),
            reach: reach.into(),
            start: self.start,
            beyond: self.beyond,
        })
    }
}

fn root<R: Rules>(sqrt_price: U256) -> f64 {
    Root::new(sqrt_price).map_or(f64::INFINITY, Root::float::<R>)
}

/// Token0 between two prices, `lo <= hi`.
#[inline]
fn amount0(lo: U256, hi: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    let scaled = U256::from(liquidity) << 96;
    let diff = hi.checked_sub(lo)?;
    if round_up {
        div_up(mul_div_up(scaled, diff, hi)?, lo)
    } else {
        mul_div(scaled, diff, hi)?.0.checked_div(lo)
    }
}

/// Token1 between two prices, `lo <= hi`.
#[inline]
fn amount1(lo: U256, hi: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    let (whole, rest) = mul_shift(U256::from(liquidity), hi.checked_sub(lo)?, 96)?;
    whole.checked_add(U256::from(rest && round_up))
}

impl Rules for Uniswap {
    type Fee = u32;
    const DIGITS: i32 = 96;
    const BIAS: i32 = 0;
    const ROUNDS_BACK: bool = false;
    const MOST: u128 = u128::MAX;

    fn sane(fee: u32) -> bool {
        fee < FEE_UNIT
    }

    fn keep(fee: u32) -> f64 {
        1.0 - f64::from(fee) / f64::from(FEE_UNIT)
    }

    fn price_at(tick: i32) -> Option<U256> {
        sqrt_price_at_tick(tick)
    }

    fn tick_at(price: U256) -> i32 {
        tick_at_sqrt_price(price)
    }

    fn full_step(
        price: U256,
        end: U256,
        liquidity: u128,
        fee: u32,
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
        let fee_paid = mul_div_up(input, U256::from(fee), U256::from(FEE_UNIT - fee))?;
        Some((
            u128::try_from(input.checked_add(fee_paid)?).ok()?,
            u128::try_from(output).ok()?,
        ))
    }

    #[inline]
    fn partial_step(
        price: U256,
        liquidity: u128,
        left: u128,
        fee: u32,
        down: bool,
    ) -> Option<(u128, U256)> {
        let input = mul(U256::from(left), U256::from(FEE_UNIT - fee))?;
        let input = div(input, U256::from(FEE_UNIT))?;
        let (output, next) = if down {
            let scaled = U256::from(liquidity) << 96;
            let den = mul(input, price).and_then(|p| p.checked_add(scaled));
            let next = match den {
                Some(den) => mul_div_up(scaled, price, den)?,
                None => div_up(scaled, scaled.checked_div(price)?.checked_add(input)?)?,
            };
            (amount1(next, price, liquidity, false)?, next)
        } else {
            // `input` is at most 128 bits, so the shift cannot overflow.
            let shifted: U256 = input << 96;
            let next = price.checked_add(shifted.checked_div(U256::from(liquidity))?)?;
            (amount0(price, next, liquidity, false)?, next)
        };
        Some((u128::try_from(output).ok()?, next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_and_floats_agree() {
        for bit in 0..192usize {
            for near in [0u64, 1, 12_345] {
                let price = (U256::ONE << bit) + (U256::from(near) << (bit / 2));
                let Some(exact) = Root::new(price) else {
                    continue;
                };
                assert_eq!(exact.get(), price);
                let float = exact.float::<Uniswap>();
                let off = float * 2f64.powi(96) / f64::from(price) - 1.0;
                assert!(off.abs() < 1e-15, "{price}: {float}");
                // To 53 digits, but no more than it is.
                let below = Root::below::<Uniswap>(float).get();
                let gap = price.abs_diff(below);
                assert!(gap <= price >> 50usize, "{price} {below}");
            }
        }
        assert_eq!(Root::below::<Uniswap>(f64::INFINITY), Root([u64::MAX; 3]));
        assert_eq!(Root::below::<Uniswap>(0.0), Root([0; 3]));
        assert!(Root::new(U256::ONE << 192).is_none());
    }

    /// Against the walk, which knows nothing of the tables: gaps without liquidity, word edges, and
    /// pools that come out of swaps.
    #[test]
    fn quotes_equal_the_walk_from_the_ticks() {
        let mut seed = 11u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let (mut compared, mut empty) = (0, 0);
        for _ in 0..400 {
            let spacing = [1, 10, 60][random(3) as usize];
            let mut net: std::collections::BTreeMap<i32, i128> = Default::default();
            for _ in 0..1 + random(5) {
                let from = (random(1_600) as i32 - 800) * spacing;
                let to = from + (1 + random(500) as i32) * spacing;
                let size = 1i128 << (20 + random(60));
                *net.entry(from).or_default() += size;
                *net.entry(to).or_default() -= size;
            }
            net.retain(|_, net| *net != 0);
            let tick = (random(1_600) as i32 - 800) * spacing + random(spacing as u64) as i32;
            let liquidity = net.range(..=tick).map(|(_, net)| net).sum::<i128>() as u128;
            empty += usize::from(liquidity == 0);
            let mut pool = V3Pool::new(&V3State {
                sqrt_price: sqrt_price_at_tick(tick).unwrap(),
                tick,
                liquidity,
                fees: [500, 3_000],
                ticks: Arc::new(Ticks {
                    spacing,
                    lo: -1_536 * spacing,
                    hi: 1_535 * spacing,
                    list: net.into_iter().collect(),
                }),
            })
            .unwrap();
            for _ in 0..4 {
                for side in [true, false] {
                    let near = |stop: u128| [stop.saturating_sub(1), stop, stop + 1];
                    let stops = pool.stop_costs(side).into_iter().flat_map(near);
                    let sizes = (0..90).map(|bit| (1u128 << bit) + u128::from(random(99)));
                    let amounts: Vec<u128> = stops.chain(sizes).filter(|a| *a > 0).collect();
                    for amount in amounts {
                        let quote = pool.quote(amount, side);
                        assert_eq!(
                            quote,
                            pool.quote_by_walking(amount, side),
                            "{amount} {pool:?}"
                        );
                        compared += usize::from(quote.is_some());
                    }
                }
                let side = random(2) == 0;
                let amount = pool.max_in(side) / u128::from(1 + random(9));
                if let Some((_, after)) = pool.swap(amount.max(1), side) {
                    pool = after;
                }
            }
        }
        assert!(compared > 50_000 && empty > 40, "{compared} {empty}");
    }

    /// A swap that ends long before a stop that takes more than 128 bits to get to.
    #[test]
    fn swaps_can_end_before_a_stop_too_far_to_count() {
        let liquidity = 10u128.pow(33);
        let pool = V3Pool::new(&V3State {
            sqrt_price: sqrt_price_at_tick(400_000).unwrap(),
            tick: 400_000,
            liquidity,
            fees: [3_000; 2],
            ticks: Arc::new(Ticks {
                spacing: 60,
                lo: 384_000,
                hi: 414_660,
                list: vec![
                    (399_900, liquidity as i128),
                    (400_080, -(liquidity as i128)),
                ],
            }),
        })
        .unwrap();
        // Worked out apart from this code, with whole numbers of any size.
        let out = Some(234_210_253_085_485_460_883_084_708_064);
        assert_eq!(pool.quote(1_000_000_000_000, true), out);
        assert_eq!(pool.quote_by_walking(1_000_000_000_000, true), out);
        let most = pool.max_in(true);
        assert!(most > 1_000_000_000_000);
        assert!(pool.quote(most, true).is_some());
        assert_eq!(pool.quote(most + 1, true), None);
    }

    /// What the price search and the gas make of a stretch whose far end is too much to count, and of
    /// steps that only fit into 128 bits one by one.
    #[test]
    fn stretches_too_large_to_count_are_searched_too() {
        let liquidity = 10i128.pow(33);
        for (lowest, most) in [
            (399_980, None),
            (399_970, Some(1_100_000_000_000_000_000_000u128)),
        ] {
            let pool = V3Pool::new(&V3State {
                sqrt_price: sqrt_price_at_tick(400_000).unwrap(),
                tick: 400_000,
                liquidity: liquidity as u128,
                fees: [3_000; 2],
                ticks: Arc::new(Ticks {
                    spacing: 10,
                    lo: 399_360,
                    hi: 401_910,
                    list: vec![(lowest, liquidity - 1), (399_990, 1), (400_010, -liquidity)],
                }),
            })
            .unwrap();
            let end = pool.max_in(true);
            assert!(pool.quote(end, true).is_some() && pool.quote_by_walking(end, true).is_some());
            assert_eq!(pool.quote(end + 1, true), None);
            let Some(amount) = most else {
                continue;
            };
            assert!(pool.quote(amount, true).is_some());
            assert_eq!(pool.gas(amount, true), TICK_GAS);
            // The search goes on past the tick at 399,990, which is 0.1% down.
            let any = crate::AnyPool::V3(&pool);
            let price = any.price(true);
            let [near, far] =
                [0.9992, 0.9988].map(|part| any.trade_down_to(price * part, true).unwrap());
            assert!(near.0 < far.0 && far.0 <= end, "{near:?} {far:?}");
            let last =
                pool.quote(far.0, true).unwrap() - pool.quote(far.0 - far.0 / 1_000, true).unwrap();
            let rate = last as f64 / (far.0 / 1_000) as f64;
            assert!((rate / price - 0.9988).abs() < 1e-5, "{}", rate / price);
        }
    }

    /// Steps of more than 128 bits. The one that the price is in must not count as free once the
    /// price has left it, as a table that is used again would have it.
    #[test]
    fn steps_too_large_to_count_are_never_free() {
        let mut seed = 5u64;
        let mut random = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let (mut moved, mut turned, mut none, mut compared) = (0, 0, 0, 0);
        for round in 0..3_000 {
            let middle = [-600_000, 600_000][round % 2];
            let spacing = 200;
            let mut net: std::collections::BTreeMap<i32, i128> = Default::default();
            for _ in 0..2 + random(4) {
                let from = middle + (random(300) as i32 - 200) * spacing;
                let to = from + (1 + random(300) as i32) * spacing;
                let size = 1i128 << (70 + random(48));
                *net.entry(from).or_default() += size;
                *net.entry(to).or_default() -= size;
            }
            net.retain(|_, net| *net != 0);
            let list: Vec<(i32, i128)> = net.into_iter().collect();
            let ticks = Arc::new(Ticks {
                spacing,
                lo: middle - 400 * spacing,
                hi: middle + 400 * spacing,
                list,
            });
            let state = |tick: i32| {
                let within = ticks.list.iter().filter(|(at, _)| *at <= tick);
                V3State {
                    sqrt_price: sqrt_price_at_tick(tick).unwrap(),
                    tick,
                    liquidity: within.map(|(_, net)| net).sum::<i128>() as u128,
                    fees: [500; 2],
                    ticks: Arc::clone(&ticks),
                }
            };
            let mut place = || middle + random(300) as i32 * spacing - 30_000 + random(200) as i32;
            let (from, to) = (state(place()), state(place()));
            let pool = V3Pool::new(&from).unwrap();
            // New tables answer all that the contract does.
            let mut others = vec![(pool.clone(), true), (V3Pool::new(&to).unwrap(), true)];
            // A table used again says what a new one does, or nothing.
            match pool.moved_to(to.sqrt_price, to.tick, to.liquidity) {
                Some(pool) => {
                    moved += 1;
                    others.push((pool, false));
                }
                None => none += 1,
            }
            for side in [true, false] {
                let most = pool.max_in(side);
                for part in [1, 2, 1_000] {
                    if let Some((_, after)) = pool.swap((most / part).max(1), side) {
                        turned += 1;
                        others.push((after, false));
                    }
                }
            }
            for (other, new) in others {
                for side in [true, false] {
                    // The largest input can be quoted, and nothing much larger.
                    let most = other.max_in(side);
                    assert!(
                        most == 0 || other.quote(most, side).is_some(),
                        "{side} {most} {other:?}"
                    );
                    let more = most.checked_add(2).and_then(|more| other.quote(more, side));
                    assert_eq!(more, None, "{side} {most} {other:?}");
                    for bit in (0..127).step_by(3) {
                        let amount = 1u128 << bit;
                        let quote = other.quote(amount, side);
                        let walk = other.quote_by_walking(amount, side);
                        // One used again can end where a new one goes on.
                        let table = [&other.tables.up, &other.tables.down][usize::from(side)];
                        let ended = !new && quote.is_none() && table.beyond.is_some();
                        assert!(
                            ended || quote == walk,
                            "{amount} {side} {quote:?} {walk:?} {table:?} {:?} {:?}",
                            other.down,
                            other.up
                        );
                        compared += usize::from(quote.is_some());
                    }
                }
            }
        }
        assert!(
            moved > 300 && turned > 3_000 && none > 30 && compared > 100_000,
            "{moved} {turned} {none} {compared}"
        );
    }

    /// Two positions end below the price, so undoing the first tick alone would leave less
    /// than zero.
    #[test]
    fn loads_a_pool_whose_liquidity_was_larger_below() {
        let state = |tick: i32, liquidity| V3State {
            sqrt_price: sqrt_price_at_tick(tick).unwrap(),
            tick,
            liquidity,
            fees: [500; 2],
            ticks: Arc::new(Ticks {
                spacing: 10,
                lo: -2560,
                hi: 2550,
                list: vec![(-100, 900), (-50, -900), (500, 5_000), (600, -5_000)],
            }),
        };
        for (tick, liquidity) in [
            (0, 100),
            (-70, 1_000),
            (-200, 100),
            (550, 5_100),
            (700, 100),
        ] {
            let pool = V3Pool::new(&state(tick, liquidity)).expect("valid pool");
            assert_eq!(pool.liquidity(), Some(liquidity));
            assert_eq!(pool.tick(), tick);
        }
    }
}
