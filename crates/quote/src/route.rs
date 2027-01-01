//! The best way to turn one token into another over many pools: which paths to take, and how
//! much to send down each.
//!
//! Give every token a price. Each pool then answers directly how much it should trade: until
//! its marginal rate matches the prices of its two tokens. The right prices are the ones at
//! which nothing is left over in any token on the way. Finding them is a smooth convex problem
//! with one unknown per token, however many paths there are (Diamandis et al.,
//! arXiv:2302.04938). Its Hessian is a graph Laplacian, so Newton's method needs few rounds.
//! Splitting over pools of one pair is the case with two tokens, and arbitrage is part of the
//! same search (Jiang and Wen, arXiv:2604.02909).
//!
//! The same prices bound what any route could pay, so tests can tell how far a result is from
//! the best possible.
//!
//! The search uses floating point. The amounts it returns are then quoted exactly, so rounding
//! can cost a sliver of the optimum but never gives a wrong output.

use crate::{EkuboPool, FluidPool, SampledPool, StablePool, V2Pool, V3Pool, v3::Stretch};
use std::{cell::Cell, ops::Range};

/// Largest value left over in a token, relative to the trade. The loss grows with its square.
const TOLERANCE: f64 = 1e-12;
/// Leftovers this small are as good as none if they no longer shrink: rounding in pools much
/// larger than the trade.
const NOISE: f64 = 1e-9;
/// Relative price change below which rounding decides the result. A trade tiny next to its pools
/// ends here.
const FINEST: f64 = 1e-14;
/// How close, relative to its rate, a pool is to trading for the search to count on it.
const BRINK: f64 = 1e-12;
/// An idle pool counts as if this share of the leftovers moved prices just up to it.
const IDLE: f64 = 0.1;
/// Longest single path tried on its own.
const HOPS: usize = 3;
const MAX_ROUNDS: usize = 100;
/// Weak pools are dropped in groups while there are this many.
const MANY: usize = 8;
/// When a search is judged by the gas of its legs, it may still lose this many.
const SLACK: f64 = 2.0;
/// Pools tried again after others were dropped, each time.
const MAX_ADDS: usize = 4;
/// Gas to borrow the input of a leg and pay it back, measured.
const LOAN_GAS: u64 = 40_000;
/// A pool that offers this many times the usual price, or keeps all but one in this many, takes no
/// part. There is next to nothing in it, and it would throw the search off.
const ABSURD: f64 = 1e3;
/// Room for rounding in a rate used as a limit.
const ROUNDING: f64 = 1.0 + 1e-9;

#[derive(Clone, Copy, Debug)]
pub enum AnyPool<'a> {
    V2(&'a V2Pool),
    V3(&'a V3Pool),
    Ekubo(&'a EkuboPool),
    Fluid(&'a FluidPool),
    Sampled(&'a SampledPool),
    /// Two tokens of a pool, by position. Edges that share a pool must share the reference, so
    /// that a route swaps in it only once: the first swap moves the price of every pair.
    Stable {
        pool: &'a StablePool,
        token0: usize,
        token1: usize,
    },
}

/// What a pool trades to reach a rate. `slope` is how fast `input` grows as the log of the rate
/// falls.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Trade {
    pub input: f64,
    pub output: f64,
    pub slope: f64,
    /// Beyond that of the smallest swap.
    pub gas: u32,
}

/// Where a pool's last trade one way ended. Prices move little between rounds, so the next one
/// ends close by.
#[derive(Debug, Default)]
pub(crate) struct Near {
    stretch: Cell<Stretch>,
    input: Cell<f64>,
}

impl AnyPool<'_> {
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        match self {
            Self::V2(p) => p.quote(amount_in, zero_for_one),
            Self::V3(p) => p.quote(amount_in, zero_for_one),
            Self::Ekubo(p) => p.quote(amount_in, zero_for_one),
            Self::Fluid(p) => p.quote(amount_in, zero_for_one),
            Self::Sampled(p) => p.quote(amount_in, zero_for_one),
            Self::Stable {
                pool,
                token0,
                token1,
            } => {
                let (from, to) = turned(*token0, *token1, zero_for_one);
                pool.quote(amount_in, from, to)
            }
        }
    }

    /// Gas that a swap of this size takes beyond the smallest one.
    fn gas(&self, amount_in: u128, zero_for_one: bool) -> u32 {
        match self {
            Self::V3(p) => p.gas(amount_in, zero_for_one),
            Self::Ekubo(p) => p.gas(amount_in, zero_for_one),
            Self::Sampled(p) => p.gas(amount_in, zero_for_one),
            Self::V2(_) | Self::Fluid(_) | Self::Stable { .. } => 0,
        }
    }

    /// Whether it cannot trade at all. Factories hold many pools without liquidity.
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::V2(p) => p.reserve0 == 0 || p.reserve1 == 0,
            Self::V3(p) => p.max_in(true) == 0 && p.max_in(false) == 0,
            Self::Ekubo(p) => p.max_in(true) == 0 && p.max_in(false) == 0,
            Self::Fluid(p) => p.max_in(true) == 0 && p.max_in(false) == 0,
            Self::Sampled(p) => p.max_in(true) == 0 && p.max_in(false) == 0,
            Self::Stable { .. } => false,
        }
    }

    /// Smallest input worth planning.
    fn min_in(&self, zero_for_one: bool) -> f64 {
        match self {
            Self::Fluid(p) => p.min_in(zero_for_one) as f64,
            _ => 1.0,
        }
    }

    /// Output per unit of input for the first unit, after the fee.
    pub(crate) fn rate(&self, zero_for_one: bool) -> f64 {
        match self {
            Self::V2(p) => p.rate(zero_for_one),
            Self::V3(p) => p.rate(zero_for_one),
            Self::Ekubo(p) => p.rate(zero_for_one),
            Self::Fluid(p) => p.rate(zero_for_one),
            Self::Sampled(p) => p.rate(zero_for_one),
            Self::Stable {
                pool,
                token0,
                token1,
            } => {
                let (from, to) = turned(*token0, *token1, zero_for_one);
                pool.rate(from, to)
            }
        }
    }

    pub(crate) fn trade_to(&self, rate: f64, zero_for_one: bool, near: &Near) -> Trade {
        match self {
            Self::V2(p) => p.trade_to(rate, zero_for_one),
            Self::V3(p) => p.trade_to(rate, zero_for_one, &near.stretch),
            Self::Ekubo(p) => p.trade_to(rate, zero_for_one, &near.stretch),
            Self::Fluid(p) => p.trade_to(rate, zero_for_one),
            Self::Sampled(p) => p.trade_to(rate, zero_for_one),
            Self::Stable {
                pool,
                token0,
                token1,
            } => {
                let (from, to) = turned(*token0, *token1, zero_for_one);
                let trade = pool.trade_to(rate, from, to, near.input.get());
                near.input.set(trade.input);
                trade
            }
        }
    }
}

fn turned<T>(a: T, b: T, zero_for_one: bool) -> (T, T) {
    if zero_for_one { (a, b) } else { (b, a) }
}

/// Whether two edges are the same pool, seen through other tokens.
fn shared(a: &AnyPool, b: &AnyPool) -> bool {
    match (a, b) {
        (AnyPool::Stable { pool: a, .. }, AnyPool::Stable { pool: b, .. }) => std::ptr::eq(*a, *b),
        (AnyPool::Sampled(a), AnyPool::Sampled(b)) => a.shares(b),
        _ => false,
    }
}

/// A pool and its two tokens, which callers number from zero.
#[derive(Clone, Copy, Debug)]
pub struct Edge<'a> {
    pub pool: AnyPool<'a>,
    pub token0: usize,
    pub token1: usize,
    /// What the smallest swap takes.
    pub gas: u32,
}

impl Edge<'_> {
    /// About what a swap of this size takes.
    pub fn swap_gas(&self, amount_in: u128, zero_for_one: bool) -> u64 {
        u64::from(self.gas) + u64::from(self.pool.gas(amount_in, zero_for_one))
    }
}

/// One swap of a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leg {
    /// Index of the pool in the edges given.
    pub pool: usize,
    pub zero_for_one: bool,
    pub amount_in: u128,
    pub amount_out: u128,
    /// The input is not in hand yet, and later legs pay it back: arbitrage folded into the
    /// trade. It takes a flash loan or a flash swap.
    pub borrowed: bool,
}

/// Swaps in an order that can be executed. Each pool appears at most once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Route {
    pub legs: Vec<Leg>,
    /// Output token left after paying back what was borrowed. Exact.
    pub amount_out: u128,
    /// About what the swaps take, without what a transaction takes anyway.
    pub gas: u64,
}

impl Route {
    /// What is left after gas.
    pub fn net(&self, gas_price: f64) -> f64 {
        self.amount_out as f64 - gas_price * self.gas as f64
    }
}

/// The most a route may take, by the estimate: a transaction may take 16.8 million.
pub const MOST_GAS: u64 = 12_000_000;

/// As [`route`], but no larger than [`MOST_GAS`]. Large trades can be worth spreading over so
/// many pools that no transaction holds them. Then gas counts as dearer until the route fits.
pub fn route_that_fits(
    edges: &[Edge],
    token_in: usize,
    token_out: usize,
    amount_in: u128,
    gas_price: f64,
    start: &[f64],
) -> Option<Route> {
    let mut price = gas_price;
    // It takes about seventeen from nothing to where it gives up.
    for _ in 0..64 {
        let found = route(edges, token_in, token_out, amount_in, price, start)?;
        if found.gas <= MOST_GAS {
            return Some(found);
        }
        // No price on gas is too low for a route that gives nothing.
        if found.amount_out == 0 {
            return None;
        }
        // From a tenth of a basis point for all of that gas.
        let least = found.amount_out as f64 * 1e-5 / MOST_GAS as f64;
        price = (price * 2.0).max(least);
        // By then the gas would be worth as much as the trade.
        if price > least * 1e5 {
            return None;
        }
    }
    None
}

/// The best route for `amount_in`. `gas_price` is what a unit of gas costs in output token, so
/// pools that do not earn theirs are left out; `amount_out` is before that cost. With `amount_in`
/// zero, this looks for arbitrage that pays in `token_out`, and has no legs if there is none.
/// `None` if the pools cannot fill it. `start` is what [`resting_prices`] gave for these pools,
/// or empty. It saves most of the work of a small trade.
pub fn route(
    edges: &[Edge],
    token_in: usize,
    token_out: usize,
    amount_in: u128,
    gas_price: f64,
    start: &[f64],
) -> Option<Route> {
    let mut search = Search::new(edges, token_in, token_out, amount_in, start)?;
    let split = search.run(None).map(|found| match gas_price > 0.0 {
        true => search.trimmed(found, gas_price),
        false => found.0,
    });
    let path = search.best_path(edges, gas_price);
    let Some(path) = path else { return split };
    // Of two that give the same, the shorter one: the search counts in floating point, and every
    // swap rounds.
    if split.as_ref().is_some_and(|split| {
        let (split_net, path_net) = (split.net(gas_price), path.net(gas_price));
        split_net > path_net || split_net == path_net && split.gas <= path.gas
    }) {
        return split;
    }
    // Build on the path, unless splitting is out of the question.
    if split.is_some() && gas_price > 0.0 {
        search.open = path.legs.iter().map(|leg| leg.pool).collect();
        if let Some(found) = search.run(None) {
            let better = search.trimmed(found, gas_price);
            if better.net(gas_price) > path.net(gas_price) {
                return Some(better);
            }
        }
    }
    Some(path)
}

/// What each token is worth when no pool has anything left to arbitrage, in some common unit.
/// Zero for tokens that no pool links to the best connected one. Every search over the same
/// pools can start here.
pub fn resting_prices(edges: &[Edge]) -> Vec<f64> {
    let tokens = edges.iter().map(|e| e.token0.max(e.token1) + 1).max();
    let links = |t: &usize| {
        edges
            .iter()
            .filter(|e| e.token0 == *t || e.token1 == *t)
            .count()
    };
    let Some(hub) = (0..tokens.unwrap_or(0)).max_by_key(links) else {
        return Vec::new();
    };
    // Any other token will do as input: none of it goes in.
    let Some(mut search) = Search::new(edges, usize::from(hub == 0), hub, 0, &[]) else {
        return Vec::new();
    };
    search.solve(None);
    search.price
}

/// What a unit of one token is worth in another, going by the deepest pools between them.
/// `start` as for [`route`]. `None` if no pools link the two.
pub fn rate(edges: &[Edge], from: usize, to: usize, start: &[f64]) -> Option<f64> {
    if from == to {
        return Some(1.0);
    }
    let search = Search::new(edges, from, to, 1, start)?;
    search.price.get(from).copied()
}

/// The token sold and the token bought.
fn ends(edge: &Edge, zero_for_one: bool) -> (usize, usize) {
    turned(edge.token0, edge.token1, zero_for_one)
}

/// A pool with what the search asks about it over and over.
struct Side<'a> {
    pool: AnyPool<'a>,
    tokens: [usize; 2],
    /// Rate for the first unit of `tokens[0]`, then of `tokens[1]`.
    rate: [f64; 2],
    /// How readily each trades from there, as in [`Trade::slope`].
    slope: [f64; 2],
    near: [Near; 2],
    gas: u32,
}

/// One planned swap, in floating point.
#[derive(Clone, Copy)]
struct Plan {
    pool: usize,
    from: usize,
    to: usize,
    trade: Trade,
    /// Of the whole swap.
    gas: f64,
}

/// A pool that a route uses.
struct Used {
    pool: usize,
    /// What it adds at the prices found, in output token.
    surplus: f64,
    gas: f64,
}

impl Used {
    /// What it adds for its gas.
    fn yields(&self) -> f64 {
        self.surplus / self.gas.max(1.0)
    }
}

/// What a swap adds at `price`.
fn surplus(p: &Plan, price: &[f64]) -> f64 {
    price[p.to] * p.trade.output - price[p.from] * p.trade.input
}

struct Search<'a> {
    sides: Vec<Side<'a>>,
    /// Pools that can trade and have a way to the output token.
    usable: Vec<usize>,
    /// Those still allowed.
    open: Vec<usize>,
    token_in: usize,
    token_out: usize,
    amount_in: u128,
    /// Value of one unit of each token, in output token.
    price: Vec<f64>,
    /// The same before the search, which leaves odd prices for tokens it stops using.
    first_price: Vec<f64>,
}

/// Prices each token without a price by the deepest pool that links it to one with a price.
fn link(sides: &[Side], price: &mut [f64]) {
    loop {
        let links = sides.iter().flat_map(|side| [(side, 0, 1), (side, 1, 0)]);
        let deepest = links
            .filter(|(side, from, to)| {
                let known = |i: &usize| price[side.tokens[*i]] > 0.0;
                !known(from) && known(to) && side.rate[*from] > 0.0
            })
            .map(|(side, from, to)| {
                let depth = price[side.tokens[to]] * side.slope[to];
                (
                    depth,
                    side.tokens[from],
                    side.rate[from] * price[side.tokens[to]],
                )
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, token, value)) = deepest else {
            return;
        };
        price[token] = value;
    }
}

impl<'a> Search<'a> {
    fn new(
        edges: &[Edge<'a>],
        token_in: usize,
        token_out: usize,
        amount_in: u128,
        start: &[f64],
    ) -> Option<Self> {
        let sides: Vec<Side> = edges
            .iter()
            .map(|e| {
                let rate = [e.pool.rate(true), e.pool.rate(false)];
                let near: [Near; 2] = Default::default();
                let slope = |i: usize, zero_for_one| {
                    if rate[i] > 0.0 {
                        e.pool.trade_to(rate[i], zero_for_one, &near[i]).slope
                    } else {
                        0.0
                    }
                };
                Side {
                    pool: e.pool,
                    tokens: [e.token0, e.token1],
                    rate,
                    slope: [slope(0, true), slope(1, false)],
                    near,
                    gas: e.gas,
                }
            })
            .collect();
        let tokens = edges.iter().map(|e| e.token0.max(e.token1) + 1);
        let tokens = tokens.max().unwrap_or(0).max(token_in.max(token_out) + 1);
        // Start from the price in the deepest pool that links each token to one with a price.
        // Going by the best rate instead would trust nearly empty pools, whose rates can be
        // absurd.
        let mut price = vec![0.0; tokens];
        for (price, start) in price.iter_mut().zip(start) {
            *price = *start;
        }
        if price[token_out] <= 0.0 && start.iter().any(|p| *p > 0.0) {
            // A token that `start` lacks: price it by the others.
            link(&sides, &mut price);
        }
        let unit = price[token_out];
        if unit > 0.0 {
            price.iter_mut().for_each(|price| *price /= unit);
        } else {
            price.fill(0.0);
        }
        price[token_out] = 1.0;
        link(&sides, &mut price);
        if token_in == token_out || (price[token_in] == 0.0 && amount_in > 0) {
            return None;
        }
        // Tokens with no way to the output token have no price and play no part. Nor does a
        // pool of one token with itself, such as ETH and WETH counted as one.
        let usable: Vec<usize> = (0..sides.len())
            .filter(|i| sides[*i].tokens.iter().all(|t| price[*t] > 0.0))
            .filter(|i| sides[*i].tokens[0] != sides[*i].tokens[1])
            .filter(|i| !edges[*i].pool.is_empty())
            .filter(|i| {
                let Side { tokens, rate, .. } = &sides[*i];
                // What a unit gives, against what it is worth.
                let offers = |way: usize| rate[way] * price[tokens[1 - way]] / price[tokens[way]];
                let best = offers(0).max(offers(1));
                best > 1.0 / ABSURD && best < ABSURD
            })
            .collect();
        Some(Self {
            sides,
            open: usable.clone(),
            usable,
            token_in,
            token_out,
            amount_in,
            first_price: price.clone(),
            price,
        })
    }

    /// The best route over the open pools, and what each pool it uses adds at those prices.
    /// `beat` is what the route has to give after gas to be worth finding, and the gas price.
    /// `None` if it cannot.
    fn run(&mut self, beat: Option<(f64, f64)>) -> Option<(Route, Vec<Used>)> {
        loop {
            let plans = self.solve(beat)?;
            let extra = self.doubled(&plans);
            if !extra.is_empty() {
                self.open.retain(|p| !extra.contains(p));
                continue;
            }
            if let Some((route, used)) = self.settle(&plans) {
                let used = plans
                    .iter()
                    .filter(|p| used.contains(&p.pool))
                    .map(|p| Used {
                        pool: p.pool,
                        surplus: self.surplus(p),
                        gas: p.gas,
                    })
                    .collect();
                return Some((route, used));
            }
            // Amounts of a few units can fail to add up. Do without the least useful pool.
            let least = plans
                .iter()
                .min_by(|a, b| self.surplus(a).total_cmp(&self.surplus(b)))?
                .pool;
            self.open.retain(|p| *p != least);
        }
    }

    /// The route after dropping pools that do not earn their gas, and taking back those that
    /// turn out to. `found` is what the open pools give.
    fn trimmed(&mut self, found: (Route, Vec<Used>), gas_price: f64) -> Route {
        let (mut best, mut used) = found;
        let mut group = usize::MAX;
        loop {
            used.sort_unstable_by(|a, b| a.yields().total_cmp(&b.yields()));
            let open: Vec<usize> = used.iter().map(|used| used.pool).collect();
            let price = self.price.clone();
            let beat = best.net(gas_price);
            // `open` starts with those that yield least, so dropping starts at the front.
            let attempt = |search: &mut Self, drop: Range<usize>, add: Option<usize>| {
                search.price.clone_from(&price);
                search.open.clear();
                search.open.extend(&open[..drop.start]);
                search.open.extend(&open[drop.end..]);
                search.open.extend(add);
                let found = search.run(Some((beat, gas_price)));
                found.filter(|(route, _)| route.net(gas_price) > beat)
            };
            // Drop the pools that add least, as long as that helps: half of the weak ones at
            // once while there are many, then one by one. Doing without a pool loses at least
            // its surplus, and saves its own gas and that of the few legs that may go with it.
            let weak = used.partition_point(|used| used.yields() < gas_price);
            group = if weak < MANY { 0 } else { group.min(weak / 2) };
            if group > 1 {
                match attempt(self, 0..group, None) {
                    Some(found) => (best, used) = found,
                    None => group /= 2,
                }
                continue;
            }
            let saved = (best.legs.len().saturating_sub(1) as f64).min(1.0 + SLACK);
            let weak = used.partition_point(|used| used.yields() < gas_price * saved);
            let mut better = (0..weak).find_map(|i| attempt(self, i..i + 1, None));
            if better.is_none() {
                let add = self.worth_adding(&open, &price, gas_price);
                better = add
                    .into_iter()
                    .find_map(|pool| attempt(self, 0..0, Some(pool)));
            }
            match better {
                Some(found) => (best, used) = found,
                None => return best,
            }
        }
    }

    /// Usable pools not in `open` that may earn their gas, best first. At prices found without a
    /// pool, its surplus is the most it can add.
    fn worth_adding(&self, open: &[usize], price: &[f64], gas_price: f64) -> Vec<usize> {
        let closed = self.usable.iter().copied().filter(|p| !open.contains(p));
        let mut worth: Vec<(f64, usize)> = closed
            .filter_map(|pool| {
                let plan = self.plan(pool, price)?;
                Some((surplus(&plan, price) - gas_price * plan.gas, pool))
            })
            .filter(|(gain, _)| *gain > 0.0)
            .collect();
        worth.sort_unstable_by(|(a, _), (b, _)| b.total_cmp(a));
        worth
            .into_iter()
            .take(MAX_ADDS)
            .map(|(_, pool)| pool)
            .collect()
    }

    /// The single path of at most [`HOPS`] pools that gives the most for the whole amount, after
    /// gas. Small trades often want just this, and dropping pools one at a time can miss it.
    fn best_path(&self, edges: &[Edge], gas_price: f64) -> Option<Route> {
        let (token_in, token_out) = (self.token_in, self.token_out);
        /// The last swap of a path.
        #[derive(Clone, Copy)]
        struct End {
            leg: Leg,
            /// Of the whole path.
            gas: u64,
            /// What came out, less all gas.
            net: f64,
        }
        // The best way to each token in each number of swaps.
        let mut most: Vec<Vec<Option<End>>> = Vec::with_capacity(HOPS);
        let way = |most: &[Vec<Option<End>>], mut token: usize| {
            let mut legs = Vec::with_capacity(HOPS);
            for step in most.iter().rev() {
                let Some(End { leg, .. }) = step[token] else {
                    break;
                };
                legs.push(leg);
                token = ends(&edges[leg.pool], leg.zero_for_one).0;
            }
            legs.reverse();
            legs
        };
        let mut best: Option<Route> = None;
        for hop in 1..=HOPS {
            let mut next: Vec<Option<End>> = vec![None; self.price.len()];
            for (pool, edge) in edges.iter().enumerate() {
                for zero_for_one in [true, false] {
                    let (from, to) = ends(edge, zero_for_one);
                    let have = match most.last() {
                        None => (from == token_in).then_some((self.amount_in, 0)),
                        Some(last) => last[from].map(|end| (end.leg.amount_out, end.gas)),
                    };
                    let apart = from != to && from != token_out && to != token_in;
                    let Some((have, spent)) =
                        have.filter(|_| apart && (hop < HOPS || to == token_out))
                    else {
                        continue;
                    };
                    // No swap beats the rate of its first unit. Most pools end here, unquoted.
                    let most_out =
                        have as f64 * self.sides[pool].rate[usize::from(!zero_for_one)] * ROUNDING;
                    let net =
                        |out: f64, gas: u64| out * self.first_price[to] - gas_price * gas as f64;
                    let least_gas = spent + u64::from(edge.gas);
                    if next[to].is_some_and(|end| end.net >= net(most_out, least_gas)) {
                        continue;
                    }
                    let Some(out) = edge.pool.quote(have, zero_for_one) else {
                        continue;
                    };
                    let gas = spent + edge.swap_gas(have, zero_for_one);
                    let net = net(out as f64, gas);
                    // A pool can only be quoted once: the first swap moves it.
                    if next[to].is_none_or(|end| net > end.net)
                        && !way(&most, from).iter().any(|leg| {
                            leg.pool == pool || shared(&edges[leg.pool].pool, &edge.pool)
                        })
                    {
                        let leg = Leg {
                            pool,
                            zero_for_one,
                            amount_in: have,
                            amount_out: out,
                            borrowed: false,
                        };
                        next[to] = Some(End { leg, gas, net });
                    }
                }
            }
            most.push(next);
            if let Some(end) = most.last().and_then(|last| last[token_out]) {
                let route = Route {
                    legs: way(&most, token_out),
                    amount_out: end.leg.amount_out,
                    gas: end.gas,
                };
                let net = route.net(gas_price);
                if best.as_ref().is_none_or(|b| net > b.net(gas_price)) {
                    best = Some(route);
                }
            }
        }
        best
    }

    /// Edges to do without, so that no pool is swapped in twice: all but the most useful one of
    /// each pool.
    fn doubled(&self, plans: &[Plan]) -> Vec<usize> {
        let beaten = |p: &&Plan| {
            plans.iter().any(|q| {
                let same = || shared(&self.sides[p.pool].pool, &self.sides[q.pool].pool);
                let rank = |p: &Plan| (self.surplus(p), p.pool);
                p.pool != q.pool && same() && rank(q) > rank(p)
            })
        };
        plans.iter().filter(beaten).map(|p| p.pool).collect()
    }

    fn surplus(&self, p: &Plan) -> f64 {
        surplus(p, &self.price)
    }

    /// What each pool trades at `price`, and what that leaves over in each token.
    fn trades(&self, price: &[f64], plans: &mut Vec<Plan>, left: &mut [f64]) {
        plans.clear();
        left.fill(0.0);
        left[self.token_in] = self.amount_in as f64;
        for pool in self.open.iter().copied() {
            if let Some(plan) = self.plan(pool, price) {
                left[plan.from] -= plan.trade.input;
                left[plan.to] += plan.trade.output;
                plans.push(plan);
            }
        }
    }

    /// What a pool trades at `price`, if anything.
    fn plan(&self, pool: usize, price: &[f64]) -> Option<Plan> {
        let side = &self.sides[pool];
        let one_way = |i: usize| {
            let (from, to) = (side.tokens[i], side.tokens[1 - i]);
            let rate = price[from] / price[to];
            (side.rate[i] > rate).then(|| {
                let trade = side.pool.trade_to(rate, i == 0, &side.near[i]);
                Plan {
                    pool,
                    from,
                    to,
                    trade,
                    gas: f64::from(side.gas) + f64::from(trade.gas),
                }
            })
        };
        one_way(0).or_else(|| one_way(1))
    }

    /// Moves the prices until nothing is left over but output token.
    fn solve(&mut self, beat: Option<(f64, f64)>) -> Option<Vec<Plan>> {
        let n = self.price.len();
        let (mut plans, mut left) = (Vec::with_capacity(self.open.len()), vec![0.0; n]);
        let (mut next, mut matrix) = (vec![0.0; n], vec![0.0; n * n]);
        let mut step = vec![0.0; n];
        let mut price = std::mem::take(&mut self.price);
        self.trades(&price, &mut plans, &mut left);
        let mut solved = false;
        let (mut least, mut stuck) = (f64::INFINITY, 0);
        for round in 0..MAX_ROUNDS {
            // Prices bound what any route pays, long before they are right. The first ones are
            // left from a search with other pools, so the gas of their legs says little.
            if let Some((beat, gas_price)) = beat
                && round > 0
            {
                let gas: f64 = plans.iter().map(|p| p.gas).sum();
                let spare = SLACK * gas / plans.len().max(1) as f64;
                if self.bound(&price, &plans) - gas_price * (gas - spare) <= beat {
                    break;
                }
            }
            #[cfg(test)]
            ROUNDS.with(|r| r.set(r.get() + 1));
            let volume: f64 = plans.iter().map(|p| price[p.from] * p.trade.input).sum();
            let scale = volume.max(price[self.token_in] * self.amount_in as f64);
            let worst = (0..n)
                .filter(|t| *t != self.token_out)
                .fold(0.0, |m: f64, t| m.max(price[t] * left[t].abs()));
            stuck = if worst < 0.5 * least { 0 } else { stuck + 1 };
            least = worst.min(least);
            if worst <= scale * TOLERANCE || (stuck > 2 && worst <= scale * NOISE) {
                solved = true;
                break;
            }
            // Newton: the leftovers as a function of the log prices have a graph Laplacian as
            // derivative, with the output token fixed.
            matrix.fill(0.0);
            let mut link = |from: usize, to: usize, weight: f64| {
                matrix[from * n + from] += weight;
                matrix[to * n + to] += weight;
                matrix[from * n + to] -= weight;
                matrix[to * n + from] -= weight;
            };
            for p in &plans {
                link(p.from, p.to, price[p.from] * p.trade.slope);
            }
            // Pools about to trade count too, or the search would stop short of them. At first
            // these link every token to the output. The other idle pools count enough to keep a step from
            // running far past them, which matters for tokens that no trade links to the rest.
            // That fades as the search closes in.
            for pool in self.open.iter().copied() {
                let side = &self.sides[pool];
                for i in [0, 1] {
                    let (from, to) = (side.tokens[i], side.tokens[1 - i]);
                    let rate = price[from] / price[to];
                    if side.rate[i] <= rate {
                        let away = rate / side.rate[i] - 1.0;
                        let full = price[from] * side.slope[i];
                        let near = away < BRINK || IDLE * worst > full * away;
                        link(from, to, if near { full } else { IDLE * worst / away });
                    }
                }
            }
            for t in 0..n {
                step[t] = -price[t] * left[t];
            }
            solve_grounded(&mut matrix, &mut step, self.token_out, scale * 1e-12);
            let longest = step.iter().fold(0.0f64, |m, s| m.max(s.abs()));
            let mut size = (0.5 / longest).min(1.0);
            // The derivative along the step rises from below zero, and is zero at the best size.
            // Take the whole step unless that overshoots, else close in on the best size.
            let along =
                |left: &[f64]| -> f64 { (0..n).map(|t| left[t] * price[t] * step[t]).sum() };
            let start = along(&left);
            let (mut low, mut high) = ((0.0, start), None);
            loop {
                for t in 0..n {
                    next[t] = price[t] * (1.0 + size * step[t]);
                }
                self.trades(&next, &mut plans, &mut left);
                let now = along(&left);
                let close = now.abs() <= -0.5 * start;
                if close || (now < 0.0 && high.is_none()) || size * longest < FINEST {
                    break;
                }
                if now < 0.0 {
                    low = (size, now);
                } else {
                    high = Some((size, now));
                }
                let Some((far, over)) = high else { break };
                let width = far - low.0;
                if width * longest < FINEST {
                    break;
                }
                // False position, kept off the ends.
                size = low.0 + width * (low.1 / (low.1 - over)).clamp(0.1, 0.9);
            }
            std::mem::swap(&mut price, &mut next);
            if size * longest < FINEST {
                solved = true;
                break;
            }
        }
        self.price = price;
        solved.then_some(plans)
    }

    /// Most output token any route could pay, by weak duality. Holds at any prices. `plans` are
    /// the trades at those prices.
    fn bound(&self, price: &[f64], plans: &[Plan]) -> f64 {
        let gain: f64 = plans.iter().map(|p| surplus(p, price)).sum();
        price[self.token_in] * self.amount_in as f64 + gain
    }

    /// Whole amounts for the plans, quoted exactly, in an order that can be executed. Also the
    /// pools used. `None` if they do not add up.
    fn settle(&self, plans: &[Plan]) -> Option<(Route, Vec<usize>)> {
        let n = self.price.len();
        let mut todo: Vec<Plan> = plans
            .iter()
            .copied()
            .filter(|p| {
                let side = &self.sides[p.pool];
                p.trade.input >= side.pool.min_in(side.tokens[0] == p.from)
            })
            .collect();
        // Pools with next to nothing in them get next to nothing, and some refuse to pay zero.
        // One refusal would void the plan, so do without them unless nobody else trades.
        let pays = |p: &Plan| p.trade.output >= 2.0;
        if todo.iter().any(pays) {
            todo.retain(pays);
        }
        let mut held = vec![0u128; n];
        let mut owed = vec![0u128; n];
        held[self.token_in] = self.amount_in;
        let mut legs = Vec::with_capacity(todo.len());
        let mut gas = 0;
        let mut swap = |p: &Plan, amount: u128, borrowed: bool, held: &mut [u128]| {
            let zero_for_one = self.sides[p.pool].tokens[0] == p.from;
            let out = self.sides[p.pool].pool.quote(amount, zero_for_one)?;
            held[p.to] = held[p.to].checked_add(out)?;
            let side = &self.sides[p.pool];
            gas += u64::from(side.gas) + u64::from(side.pool.gas(amount, zero_for_one));
            gas += if borrowed { LOAN_GAS } else { 0 };
            legs.push(Leg {
                pool: p.pool,
                zero_for_one,
                amount_in: amount,
                amount_out: out,
                borrowed,
            });
            Some(())
        };
        // Output token spent on the way has to be borrowed.
        let mut borrow: Vec<Plan> = Vec::new();
        let from_output = |p: &Plan| p.from == self.token_out;
        borrow.extend(todo.iter().copied().filter(from_output));
        todo.retain(|p| !from_output(p));
        loop {
            for p in borrow.drain(..) {
                let amount = p.trade.input as u128;
                swap(&p, amount, true, &mut held)?;
                owed[p.from] = owed[p.from].checked_add(amount)?;
            }
            if todo.is_empty() {
                break;
            }
            // A token is ready to be sold once nothing left to do can bring in more of it.
            let ready = todo
                .iter()
                .map(|p| p.from)
                .find(|t| todo.iter().all(|p| p.to != *t));
            let Some(token) = ready else {
                // A cycle. Break it at a token that is also sold for good, so that sale can
                // take up the rounding.
                let back = |p: &Plan| reaches(&todo, p.to, p.from);
                let token = todo
                    .iter()
                    .filter(|p| !back(p))
                    .map(|p| p.from)
                    .find(|t| todo.iter().any(|p| p.from == *t && back(p)))?;
                let (now, later) = todo.iter().partition(|p| p.from == token && back(p));
                (borrow, todo) = (now, later);
                continue;
            };
            let mut sales: Vec<(Plan, u128)> = todo
                .iter()
                .filter(|p| p.from == token)
                .map(|p| (*p, p.trade.input as u128))
                .collect();
            todo.retain(|p| p.from != token);
            // The search leaves a sliver over or short. The largest sale with room takes it.
            sales.sort_unstable_by_key(|(p, amount)| (p.trade.slope > 0.0, *amount));
            let have = held[token].checked_sub(owed[token])?;
            (held[token], owed[token]) = (0, 0);
            let planned = sales
                .iter()
                .try_fold(0u128, |sum, (_, amount)| sum.checked_add(*amount))?;
            let (_, largest) = sales.last_mut()?;
            *largest = (*largest + have.saturating_sub(planned))
                .checked_sub(planned.saturating_sub(have))?;
            for (p, amount) in sales.iter().rev().filter(|(_, amount)| *amount > 0) {
                swap(p, *amount, false, &mut held)?;
            }
        }
        if held[self.token_in] > 0 || owed.iter().enumerate().any(|(t, o)| *o > held[t]) {
            // Input left unsold, or a debt that rounding left short.
            return None;
        }
        let used = legs.iter().map(|leg| leg.pool).collect();
        let amount_out = held[self.token_out] - owed[self.token_out];
        let route = Route {
            legs,
            amount_out,
            gas,
        };
        Some((route, used))
    }
}

/// Whether following `plans` leads from one token to another.
fn reaches(plans: &[Plan], from: usize, to: usize) -> bool {
    let mut seen = vec![from];
    let mut i = 0;
    while let Some(token) = seen.get(i).copied() {
        if token == to {
            return true;
        }
        for p in plans.iter().filter(|p| p.from == token) {
            if !seen.contains(&p.to) {
                seen.push(p.to);
            }
        }
        i += 1;
    }
    false
}

/// Solves `matrix * x = x` in place for a symmetric positive semidefinite matrix, with
/// `x[ground]` held at zero. `floor` is added to the diagonal, for tokens nothing trades.
fn solve_grounded(matrix: &mut [f64], x: &mut [f64], ground: usize, floor: f64) {
    let n = x.len();
    x[ground] = 0.0;
    for t in 0..n {
        matrix[ground * n + t] = 0.0;
        matrix[t * n + ground] = 0.0;
        matrix[t * n + t] += floor;
    }
    matrix[ground * n + ground] = 1.0;
    for i in 0..n {
        let (above, below) = matrix.split_at_mut((i + 1) * n);
        let pivot_row = &above[i * n..];
        let pivot = pivot_row[i].max(floor);
        for (k, row) in below.chunks_exact_mut(n).enumerate() {
            let factor = row[i] / pivot;
            if factor != 0.0 {
                for j in i..n {
                    row[j] -= factor * pivot_row[j];
                }
                x[i + 1 + k] -= factor * x[i];
            }
        }
    }
    for i in (0..n).rev() {
        let row = &matrix[i * n..(i + 1) * n];
        let known: f64 = (i + 1..n).map(|j| row[j] * x[j]).sum();
        x[i] = (x[i] - known) / row[i].max(floor);
    }
}

#[cfg(test)]
thread_local!(static ROUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        math::sqrt_price_at_tick,
        v3::{Ticks, V3State},
    };
    use ruint::aliases::U256;
    use std::sync::Arc;

    /// Most output token any route could pay, going by the prices a search ended with.
    fn best_possible(search: &Search) -> f64 {
        let (mut plans, mut left) = (Vec::new(), vec![0.0; search.price.len()]);
        search.trades(&search.price, &mut plans, &mut left);
        search.bound(&search.price, &plans)
    }

    const E18: u128 = 10u128.pow(18);
    const GAS: u32 = 100_000;

    /// The gas price at which each leg costs this much.
    fn price(leg: u128) -> f64 {
        leg as f64 / f64::from(GAS)
    }

    fn pool(reserve0: u128, reserve1: u128) -> V2Pool {
        V2Pool::new(reserve0, reserve1)
    }

    /// One contract sampled under three pairs of tokens. A swap in it changes what it gives in the
    /// others, so a route has to pick one.
    #[test]
    fn a_sampled_pool_is_used_once_per_route() {
        use crate::SampledPool;
        let sampled = |rate: f64| {
            let side = |rate: f64| {
                let give = |n: u32| {
                    let x = E18 << n;
                    (x, (x as f64 * rate) as u128)
                };
                (0..12).map(give).collect()
            };
            SampledPool::new([side(rate), side(0.99 / rate)]).unwrap()
        };
        let free = [sampled(1.02), sampled(1.02), sampled(0.99)];
        let owned = free.clone().map(|pool| pool.owned_by([7; 20]));
        let ends = [(0, 1), (1, 2), (0, 2)];
        let swaps = |pools: &[SampledPool; 3]| {
            let edge = |(pool, (token0, token1))| Edge {
                pool: AnyPool::Sampled(pool),
                token0,
                token1,
                gas: GAS,
            };
            let edges: Vec<Edge> = pools.iter().zip(ends).map(edge).collect();
            let found = route(&edges, 0, 2, 100 * E18, 0.0, &[]).unwrap();
            check(&edges, &found, 0, 2, 100 * E18);
            found.legs.len()
        };
        assert!(swaps(&free) >= 2);
        assert_eq!(swaps(&owned), 1);
    }

    /// Anybody can make a pool at any price and fee, with next to nothing in it.
    #[test]
    fn absurd_pools_do_no_harm() {
        use crate::ekubo::{EkuboPool, EkuboState, sqrt_price_at_tick};
        const USDC: u128 = 1_000_000;
        let good = [
            pool(3_000 * E18, 9_000_000 * USDC),
            pool(500 * E18, 1_502_000 * USDC),
        ];
        fn edge(pool: AnyPool<'_>) -> Edge<'_> {
            Edge {
                pool,
                token0: 0,
                token1: 1,
                gas: GAS,
            }
        }
        let clean: Vec<Edge> = good.iter().map(|pool| edge(AnyPool::V2(pool))).collect();
        let prices = resting_prices(&clean);
        assert!(
            EkuboPool::new(
                &EkuboState::over_all(
                    sqrt_price_at_tick(0).unwrap(),
                    0,
                    1 << 24,
                    u64::MAX - (1 << 20)
                )
                .unwrap()
            )
            .is_none()
        );
        for tick in [
            -88_000_000,
            -56_000_000,
            -30_000_000,
            -20_000_000,
            0,
            40_000_000,
        ] {
            for fee in [0, 1 << 40, 1 << 62, 1 << 63] {
                // Worth ten dollars, one, and next to nothing.
                let root = (f64::from(tick) / 2.0 * 1.000001f64.ln()).exp();
                let ten = (1e7 / root).min(3e15 * root);
                for liquidity in [ten, ten / 10.0, ten / 1e5].map(|l| l as u128 + 1) {
                    let price = sqrt_price_at_tick(tick).unwrap();
                    let state = EkuboState::over_all(price, tick, liquidity, fee).unwrap();
                    let bad = [
                        EkuboPool::new(&state).unwrap(),
                        EkuboPool::new(&state).unwrap(),
                    ];
                    let mut edges = Vec::new();
                    edges.extend(good.iter().map(|pool| edge(AnyPool::V2(pool))));
                    edges.extend(bad.iter().map(|pool| edge(AnyPool::Ekubo(pool))));
                    let now = resting_prices(&edges);
                    let off = now[0] / now[1] / (prices[0] / prices[1]) - 1.0;
                    assert!(off.abs() < 0.01, "{tick} {fee} {liquidity}: {off}");
                    for (from, to, amount) in
                        [(0, 1, E18), (1, 0, 40_000 * USDC), (0, 1, E18 / 1_000_000)]
                    {
                        for start in [&now[..], &[]] {
                            for gas_price in [0.0, 1e-6] {
                                let best = route(&clean, from, to, amount, gas_price, &prices);
                                let found = route(&edges, from, to, amount, gas_price, start);
                                let [best, found] = [best, found].map(|r| r.unwrap().amount_out);
                                assert!(
                                    found as f64 >= best as f64 * 0.9999,
                                    "{tick} {fee} {liquidity} {amount}: {found}, not {best}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Pools of the same two tokens.
    fn pair(pools: &[V2Pool]) -> Vec<Edge<'_>> {
        graph(pools, &vec![(0, 1); pools.len()])
    }

    fn graph<'a>(pools: &'a [V2Pool], tokens: &[(usize, usize)]) -> Vec<Edge<'a>> {
        let edge = |(pool, (token0, token1)): (&'a V2Pool, &(usize, usize))| Edge {
            pool: AnyPool::V2(pool),
            token0: *token0,
            token1: *token1,
            gas: GAS,
        };
        pools.iter().zip(tokens).map(edge).collect()
    }

    /// Replays a route with nothing but its own amounts.
    fn check(edges: &[Edge], r: &Route, token_in: usize, token_out: usize, amount_in: u128) {
        let mut held = [0i128; 16];
        held[token_in] = amount_in as i128;
        let mut used = Vec::new();
        for leg in &r.legs {
            let e = &edges[leg.pool];
            let (from, to) = if leg.zero_for_one {
                (e.token0, e.token1)
            } else {
                (e.token1, e.token0)
            };
            assert!(leg.borrowed || held[from] >= leg.amount_in as i128);
            assert_eq!(
                e.pool.quote(leg.amount_in, leg.zero_for_one),
                Some(leg.amount_out)
            );
            assert!(!used.contains(&leg.pool));
            used.push(leg.pool);
            held[from] -= leg.amount_in as i128;
            held[to] += leg.amount_out as i128;
        }
        assert!(held.iter().all(|h| *h >= 0), "{held:?}");
        assert_eq!(held[token_in], 0);
        assert_eq!(held[token_out], r.amount_out as i128);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    #[test]
    fn beats_every_split_on_a_fine_grid() {
        let pools = [pool(1_000 * E18, 2_000 * E18), pool(300 * E18, 601 * E18)];
        for total in [E18 / 100, E18, 50 * E18, 5_000 * E18] {
            let edges = pair(&pools);
            let r = route(&edges, 0, 1, total, 0.0, &[]).unwrap();
            check(&edges, &r, 0, 1, total);
            let grid = (0..=10_000u128)
                .map(|k| {
                    let x = total / 10_000 * k;
                    let q = |p: &V2Pool, x| p.quote(x, true).unwrap_or(0);
                    q(&pools[0], x) + q(&pools[1], total - x)
                })
                .max()
                .unwrap();
            assert!(r.amount_out + 2 >= grid, "{total}: {}", r.amount_out);
        }
    }

    #[test]
    fn finds_arbitrage_only_when_there_is_some() {
        let fair = pool(1_000 * E18, 2_000 * E18);
        let near = pool(500 * E18, 1_001 * E18); // Within the two fees.
        let far = pool(500 * E18, 1_100 * E18);
        let none = [fair, near];
        assert_eq!(
            route(&pair(&none), 0, 1, 0, 0.0, &[]),
            Some(Route::default())
        );
        let some = [fair, far];
        let r = route(&pair(&some), 0, 1, 0, 0.0, &[]).unwrap();
        check(&pair(&some), &r, 0, 1, 0);
        assert!(r.legs[0].borrowed && r.amount_out > 0);
        // Folding it into a trade beats trading alone.
        let with = route(&pair(&some), 0, 1, E18, 0.0, &[]).unwrap().amount_out;
        assert!(with > far.quote(E18, true).unwrap() + r.amount_out * 9 / 10);
    }

    #[test]
    fn leaves_out_pools_that_do_not_earn_their_gas() {
        let pools = [pool(1_000 * E18, 2_000 * E18), pool(10 * E18, 20 * E18)];
        assert_eq!(
            route(&pair(&pools), 0, 1, E18, 0.0, &[])
                .unwrap()
                .legs
                .len(),
            2
        );
        let r = route(&pair(&pools), 0, 1, E18, price(E18 / 100), &[]).unwrap();
        assert_eq!(r.legs.len(), 1);
        assert_eq!(Some(r.amount_out), pools[0].quote(E18, true));
    }

    #[test]
    fn large_trades_fit_in_a_transaction() {
        // Three hundred equal pools: without a price on gas, a trade uses all of them.
        let pools = vec![V2Pool::new(E18, E18); 300];
        let edges: Vec<_> = pools
            .iter()
            .map(|pool| Edge {
                pool: AnyPool::V2(pool),
                token0: 0,
                token1: 1,
                gas: 60_000,
            })
            .collect();
        let all = route(&edges, 0, 1, 10 * E18, 0.0, &[]).unwrap();
        assert!(all.gas > MOST_GAS);
        let fits = route_that_fits(&edges, 0, 1, 10 * E18, 0.0, &[]).unwrap();
        assert!(
            fits.gas <= MOST_GAS && fits.gas > MOST_GAS / 3,
            "{}",
            fits.gas
        );
        assert!(fits.amount_out < all.amount_out);
        assert!(fits.amount_out as f64 > all.amount_out as f64 * 0.9);
        // Small ones stay as they are.
        let small = &edges[..5];
        assert_eq!(
            route(small, 0, 1, E18, 0.0, &[]),
            route_that_fits(small, 0, 1, E18, 0.0, &[])
        );
    }

    /// Anybody can open hundreds of pools whose token is worth next to nothing. A trade larger than
    /// any of them holds takes them all, and each pays less than one unit.
    #[test]
    fn gives_up_on_a_large_route_that_gives_nothing() {
        let tick = -400_020;
        let pools: Vec<_> = (0..200)
            .map(|_| {
                let liquidity = 1_000_000;
                let ticks = Ticks {
                    spacing: 60,
                    lo: tick - 15_360,
                    hi: tick + 15_360,
                    list: vec![(tick - 60, liquidity), (tick + 60, -liquidity)],
                };
                V3Pool::new(&V3State {
                    sqrt_price: sqrt_price_at_tick(tick).unwrap(),
                    tick,
                    liquidity: liquidity as u128,
                    fees: [3_000; 2],
                    ticks: Arc::new(ticks),
                })
                .unwrap()
            })
            .collect();
        let edges: Vec<_> = pools
            .iter()
            .map(|pool| Edge {
                pool: AnyPool::V3(pool),
                token0: 0,
                token1: 1,
                gas: 85_000,
            })
            .collect();
        let amount = pools[0].max_in(true) * 190;
        let all = route(&edges, 0, 1, amount, 0.0, &[]).unwrap();
        assert!(all.amount_out == 0 && all.gas > MOST_GAS, "{all:?}");
        assert_eq!(route_that_fits(&edges, 0, 1, amount, 0.0, &[]), None);
    }

    #[test]
    fn refuses_what_it_cannot_fill() {
        assert_eq!(route(&[], 0, 1, 1, 0.0, &[]), None);
        assert_eq!(route(&[], 0, 1, 0, 0.0, &[]), Some(Route::default()));
        let pools = [pool(E18, E18)];
        assert_eq!(route(&graph(&pools, &[(0, 2)]), 0, 1, E18, 0.0, &[]), None);
    }

    /// No other route can pay more than the bound, so being next to it is being the best.
    #[test]
    fn reaches_the_bound_on_random_graphs() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut borrowed, mut hops) = (0, 0);
        for case in 0..20_000 {
            let tokens = 2 + (rng.next() % 7) as usize;
            // Prices off by up to a few percent, so some graphs hold arbitrage.
            let noise = [0.0, 0.002, 0.03][case % 3];
            let value: Vec<f64> = (0..tokens).map(|_| 10f64.powf(rng.unit() * 6.0)).collect();
            let (mut pools, mut ends) = (Vec::new(), Vec::new());
            for i in 0..tokens + (rng.next() % 12) as usize {
                // A ring first, so there is always a way.
                let a = i % tokens;
                let b = if i < tokens {
                    (a + 1) % tokens
                } else {
                    (a + 1 + rng.next() as usize % (tokens - 1)) % tokens
                };
                let size = 10f64.powf(22.0 + rng.unit() * 4.0);
                let off = 1.0 + noise * (rng.unit() - 0.5);
                pools.push(pool(
                    (size / value[a]) as u128,
                    (size / value[b] * off) as u128,
                ));
                ends.push((a, b));
            }
            let amount = (10f64.powf(18.0 + rng.unit() * 8.0) / value[0]) as u128;
            let edges = graph(&pools, &ends);
            let mut search = Search::new(&edges, 0, 1, amount, &[]).unwrap();
            let (r, _) = search.run(None).unwrap_or_else(|| panic!("case {case}"));
            check(&edges, &r, 0, 1, amount);
            let bound = best_possible(&search);
            // Large arbitrage next to a small trade blurs the bound itself.
            let sold = |l: &Leg| {
                let e = &edges[l.pool];
                let from = if l.zero_for_one { e.token0 } else { e.token1 };
                l.amount_in as f64 * search.price[from]
            };
            let volume: f64 = r.legs.iter().map(sold).sum();
            assert!(
                r.amount_out as f64 >= bound * (1.0 - 1e-9) - volume * 1e-14 - 100.0,
                "case {case}: {} of {bound}",
                r.amount_out
            );
            borrowed += usize::from(r.legs.iter().any(|l| l.borrowed));
            hops += usize::from(r.legs.len() > 3);
        }
        println!(
            "same as: rounds per solve {}",
            ROUNDS.get() as f64 / 20_000.0
        );
        assert!(borrowed > 1_000 && hops > 1_000, "{borrowed} {hops}");
    }

    /// Down to one unit, where floating point says little.
    #[test]
    fn routes_dust() {
        let pools = [
            pool(1_000 * E18, 2_000 * E18),
            pool(3_000 * E18, 6_001 * E18),
            pool(500 * E18, 700 * E18),
            pool(900 * E18, 1_300 * E18),
        ];
        let edges = graph(&pools, &[(0, 1), (0, 1), (0, 2), (2, 1)]);
        for amount in (0..60).map(|i| 1u128 << i) {
            for cost in [0, 1, 1_000] {
                let r = route(&edges, 0, 1, amount, price(cost), &[]).unwrap();
                check(&edges, &r, 0, 1, amount);
                let best = pools[1].quote(amount, true).unwrap();
                assert!(r.amount_out >= best, "{amount} {cost}: {}", r.amount_out);
            }
        }
    }

    /// Against every subset of pools, dropping one at a time loses little.
    #[test]
    fn choosing_pools_by_gas_is_close_to_trying_every_subset() {
        let mut rng = Rng(7);
        let (mut worst, mut same) = (0.0f64, 0);
        for _ in 0..300 {
            let ends = [(0, 1), (0, 1), (0, 2), (2, 1), (0, 3), (3, 1), (2, 3)];
            let pools: Vec<V2Pool> = ends
                .iter()
                .map(|_| {
                    let size = 10f64.powf(21.0 + rng.unit() * 2.0);
                    pool(size as u128, (size * (1.0 + 0.01 * rng.unit())) as u128)
                })
                .collect();
            let (amount, cost) = (100 * E18, E18 / 20);
            let edges = graph(&pools, &ends);
            let net = |r: &Route| r.net(price(cost));
            let greedy = route(&edges, 0, 1, amount, price(cost), &[]).unwrap();
            check(&edges, &greedy, 0, 1, amount);
            let best = (1u32..1 << edges.len())
                .filter_map(|mask| {
                    let mut s = Search::new(&edges, 0, 1, amount, &[])?;
                    s.open.retain(|p| mask >> p & 1 == 1);
                    Some(net(&s.run(None)?.0))
                })
                .fold(0.0, f64::max);
            let loss = 1.0 - net(&greedy) / best;
            same += usize::from(loss < 1e-9);
            worst = worst.max(loss);
        }
        println!("same as the best subset {same}/300, worst loss {worst:.2e}");
        assert!(worst < 1e-3 && same > 250);
    }

    /// Pools that take very different gas: nothing pays less after gas than any one path.
    #[test]
    fn no_single_path_is_better_after_gas() {
        fn best(edges: &[Edge], from: usize, amount: u128, gas: u64, price: f64, hops: u32) -> f64 {
            if from == 1 {
                return amount as f64 - price * gas as f64;
            }
            if hops == 0 {
                return f64::NEG_INFINITY;
            }
            let on = |e: &Edge| {
                let zero_for_one = e.token0 == from;
                let to = if zero_for_one { e.token1 } else { e.token0 };
                if !zero_for_one && e.token1 != from || to == 0 {
                    return None;
                }
                let out = e.pool.quote(amount, zero_for_one)?;
                let gas = gas + e.swap_gas(amount, zero_for_one);
                Some(best(edges, to, out, gas, price, hops - 1))
            };
            edges
                .iter()
                .filter_map(on)
                .fold(f64::NEG_INFINITY, f64::max)
        }
        let mut rng = Rng(11);
        for case in 0..3_000 {
            let value: Vec<f64> = (0..5).map(|_| 10f64.powf(rng.unit() * 12.0)).collect();
            let (mut pools, mut ends) = (Vec::new(), Vec::new());
            for i in 0..16 {
                let a = i % 5;
                let b = (a + 1 + rng.next() as usize % 4) % 5;
                let size = 10f64.powf(24.0 + rng.unit() * 6.0);
                let off = 1.0 + 0.004 * rng.unit();
                let reserve = |t: usize| size / value[t];
                pools.push(pool(reserve(a) as u128, (reserve(b) * off) as u128));
                ends.push((a, b));
            }
            let mut edges = graph(&pools, &ends);
            for edge in &mut edges {
                edge.gas = 50_000 + (rng.next() % 300_000) as u32;
            }
            let worth = 10f64.powf(23.0 + rng.unit() * 3.0);
            // A swap costs from nearly nothing to about a hundredth of the trade.
            let price = worth / value[1] / 1e5 * 10f64.powf(-2.0 - 4.0 * rng.unit());
            let amount = (worth / value[0]) as u128;
            let Some(found) = route(&edges, 0, 1, amount, price, &[]) else {
                continue;
            };
            check(&edges, &found, 0, 1, amount);
            // Close calls may go either way.
            let best = best(&edges, 0, amount, 0, price, 3);
            let net = found.net(price);
            assert!(
                net >= best - best.abs() * 1e-3,
                "case {case}: {net} of {best}"
            );
        }
    }

    /// A pool of three tokens beside pools of two. The route may use it once, its amounts must
    /// hold when replayed, and it must pay at least as much as any single pool.
    #[test]
    fn routes_through_a_pool_of_three_tokens() {
        let stable = crate::StablePool::new(crate::stable::StableState {
            balances: vec![30_000_000 * E18, 25_000_000 * E18, 110_000_000 * E18],
            rates: vec![ruint::aliases::U256::from(E18); 3],
            amp: 4_000,
            fee: 1_500_000,
            offpeg: 0,
            admin_fee: 5_000_000_000,
            legacy: true,
        })
        .unwrap();
        let v2 = [
            pool(3_000 * E18, 9_000_000 * E18),
            pool(2_000 * E18, 6_010_000 * E18),
            pool(1_000 * E18, 2_990_000 * E18),
        ];
        // Tokens: 0 to 2 in the stable pool, 3 is ether.
        let mut edges = graph(&v2, &[(3, 0), (3, 1), (3, 2)]);
        for (token0, token1) in [(0, 1), (0, 2), (1, 2)] {
            let pool = AnyPool::Stable {
                pool: &stable,
                token0,
                token1,
            };
            edges.push(Edge {
                pool,
                token0,
                token1,
                gas: GAS,
            });
        }
        let mut through = 0;
        for amount in [E18 / 100, E18, 50 * E18, 700 * E18, 5_000 * E18] {
            for (from, to) in [(3, 0), (3, 1), (3, 2), (0, 3), (1, 2), (2, 0)] {
                for cost in [0, E18 / 1000] {
                    let found = route(&edges, from, to, amount, price(cost), &[]).unwrap();
                    let inside: Vec<_> = found.legs.iter().filter(|l| l.pool >= 3).collect();
                    assert!(inside.len() <= 1, "{:?}", found.legs);
                    through += inside.len();
                    let mut held = [0i128; 4];
                    held[from] = amount as i128;
                    for leg in &found.legs {
                        let edge = &edges[leg.pool];
                        let out = edge.pool.quote(leg.amount_in, leg.zero_for_one);
                        assert_eq!(out, Some(leg.amount_out));
                        let (a, b) = ends(edge, leg.zero_for_one);
                        held[a] -= leg.amount_in as i128;
                        held[b] += leg.amount_out as i128;
                        assert!(leg.borrowed || held[a] >= 0);
                    }
                    assert_eq!(held[to], found.amount_out as i128);
                    let single = edges
                        .iter()
                        .filter_map(|e| match (e.token0, e.token1) {
                            ends if ends == (from, to) => e.pool.quote(amount, true),
                            ends if ends == (to, from) => e.pool.quote(amount, false),
                            _ => None,
                        })
                        .max();
                    let net = found.amount_out as i128 - (cost * found.legs.len() as u128) as i128;
                    assert!(net >= single.unwrap_or(0) as i128 - cost as i128 - 1000);
                }
            }
        }
        assert!(through > 30, "the stable pool was hardly used: {through}");
    }

    /// Nearly empty pools with absurd prices, in a loop. Prices that follow the best rate
    /// around it grow without end.
    /// Selling more than the pools can take empties them all, and the rest goes to one that
    /// takes any amount for next to nothing.
    #[test]
    fn empties_pools_that_run_out() {
        let mut rng = Rng(5);
        for _ in 0..200 {
            let pools: Vec<V3Pool> = (0..6)
                .map(|_| {
                    let liquidity = 1000 * E18 + u128::from(rng.next()) * 100;
                    let state = V3State {
                        sqrt_price: U256::ONE << 96usize,
                        tick: 0,
                        liquidity,
                        fees: [500; 2],
                        ticks: std::sync::Arc::new(crate::v3::Ticks {
                            spacing: 10,
                            lo: -1000,
                            hi: 1000,
                            list: vec![(-100, liquidity as i128), (100, -(liquidity as i128))],
                        }),
                    };
                    V3Pool::new(&state).unwrap()
                })
                .collect();
            let deep = pool(E18, E18);
            let v3 = pools.iter().map(AnyPool::V3);
            let edges: Vec<Edge> = v3
                .chain([AnyPool::V2(&deep)])
                .map(|pool| Edge {
                    pool,
                    token0: 0,
                    token1: 1,
                    gas: GAS,
                })
                .collect();
            let room: u128 = pools.iter().map(|p| p.max_in(true)).sum();
            let all: u128 = pools
                .iter()
                .map(|p| p.quote(p.max_in(true), true).unwrap())
                .sum();
            for times in [2, 5, 50] {
                let r = route(&edges, 0, 1, room * times, 0.0, &[]).unwrap();
                check(&edges, &r, 0, 1, room * times);
                assert!(r.amount_out > all, "{} of {all}", r.amount_out);
            }
        }
    }

    #[test]
    fn starts_from_deep_pools_not_from_absurd_ones() {
        let deep = 1_000_000 * E18;
        let pools = [
            pool(deep, deep),
            pool(deep, 2 * deep),
            pool(deep / 2, deep),
            pool(1_000, E18),
            pool(1_000, E18),
            pool(1_000, E18),
            pool(E18, 1_000),
        ];
        let ends = [(0, 1), (1, 2), (0, 2), (0, 1), (1, 2), (2, 0), (2, 3)];
        let edges = graph(&pools, &ends);
        for (from, to) in [(0, 2), (2, 0), (1, 0), (1, 2)] {
            let amount = 10_000 * E18;
            let mut search = Search::new(&edges, from, to, amount, &[]).unwrap();
            ROUNDS.with(|r| r.set(0));
            let (found, _) = search.run(None).unwrap();
            let rounds = ROUNDS.with(|r| r.get());
            assert!(rounds < 40, "{from}->{to}: {rounds} rounds");
            let bound = best_possible(&search);
            assert!(
                found.amount_out as f64 >= bound * (1.0 - 1e-9),
                "{from}->{to}"
            );
        }
    }
}
