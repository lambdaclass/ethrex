//! Which pools to follow where anybody can make more.

use crate::{Kind, Pool, QuoteError, State, asked::ordered};
use ethrex_common::{Address, H256};
use ethrex_quote::{V3Pool, math::sqrt_price_at_tick};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
};

/// The two tokens as the pool has them.
type Tokens = (Address, Address);
/// Usual settings come first, and then depth. The id tells two apart that are as good.
pub(crate) type Rank = (bool, u128, H256);
/// Settings remembered at most of pools that are not followed, unless [`Keys::room`] is set: some
/// 20 MB.
const MAX_KEYS: usize = 200_000;
/// And of those of one pair.
const MOST_KEYS_OF_A_PAIR: usize = 2_000;

/// Square roots of what pairs trade at on the older exchanges: of the second token for the first, as
/// [`ordered`] has them.
pub(crate) struct Going(HashMap<Tokens, f64>);

impl Going {
    pub fn of<'a>(pools: impl IntoIterator<Item = &'a Pool>) -> Self {
        let mut prices: HashMap<Tokens, Vec<(f64, f64)>> = HashMap::new();
        for pool in pools {
            let (price, [one, two]) = match (&pool.kind, &pool.state) {
                (_, State::V2(state)) => {
                    let held = [state.reserve0, state.reserve1].map(|held| held as f64);
                    ((held[1] / held[0]).sqrt(), held)
                }
                (Kind::V3 { .. }, State::V3(state)) => {
                    let price = f64::from(state.sqrt_price()) / 2f64.powi(96);
                    (price, held(state, price))
                }
                _ => continue,
            };
            // Each pool counts for what it holds of both tokens. Whatever the price it claims, that
            // much takes real money, which others can trade away if the price is off.
            let weight = (one * two).sqrt();
            if price.is_finite() && price > 0.0 && weight.is_finite() && weight > 0.0 {
                let tokens = (pool.token0, pool.token1);
                let price = turned(tokens, price);
                let prices = prices.entry(ordered(tokens.0, tokens.1)).or_default();
                prices.push((price, weight));
            }
        }
        // The one in the middle, by weight.
        let middle = |mut prices: Vec<(f64, f64)>| {
            prices.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            let mut left = prices.iter().map(|(_, weight)| weight).sum::<f64>() / 2.0;
            let mut prices = prices.into_iter();
            prices.find_map(|(price, weight)| {
                left -= weight;
                (left <= 0.0).then_some(price)
            })
        };
        let all = prices.into_iter();
        Self(
            all.filter_map(|(tokens, prices)| Some((tokens, middle(prices)?)))
                .collect(),
        )
    }

    /// Liquidity, less what a price far from the going one makes of it. Far out it costs next to
    /// nothing to have as much as the deepest pools there are. `price` is a square root.
    pub fn depth(&self, tokens: Tokens, price: f64, liquidity: u128) -> u128 {
        let Some(going) = self.0.get(&ordered(tokens.0, tokens.1)) else {
            return liquidity;
        };
        let off = turned(tokens, price) / going;
        let share = off.min(1.0 / off);
        if share.is_finite() && share < 1.0 {
            (liquidity as f64 * share) as u128
        } else if share.is_finite() {
            liquidity
        } else {
            0
        }
    }
}

/// A price as it is for the tokens in order.
fn turned((a, b): Tokens, price: f64) -> f64 {
    if crate::as_erc20(a) < crate::as_erc20(b) {
        price
    } else {
        1.0 / price
    }
}

/// What a pool holds of its tokens between the ticks around its price, a square root. The distances
/// are exact: right next to a tick, any amount of liquidity takes next to nothing of one token.
fn held(pool: &V3Pool, price: f64) -> [f64; 2] {
    let (ticks, here) = (pool.ticks(), pool.sqrt_price());
    let tick = pool.tick();
    let above = ticks.list.partition_point(|(other, _)| *other <= tick);
    let at = |i: Option<usize>, end: i32| {
        let tick = i.and_then(|i| ticks.list.get(i)).map_or(end, |(t, _)| *t);
        sqrt_price_at_tick(tick).unwrap_or(here)
    };
    let low = at(above.checked_sub(1), ticks.lo);
    let high = at(Some(above), ticks.hi);
    let [up, down] = [high.saturating_sub(here), here.saturating_sub(low)]
        .map(|distance| f64::from(distance) / 2f64.powi(96));
    let liquidity = pool.liquidity().unwrap_or_default() as f64;
    [up / (price * (price + up)), down].map(|held| liquidity * held)
}

/// Who stays of the pools of some pairs when new ones come.
pub(crate) struct Settled<K> {
    /// New ones to follow.
    pub taken: Vec<(K, Pool)>,
    /// New ones that are not worth it, or of no use yet.
    pub left: Vec<K>,
    /// Those followed so far that make room, by what tells them apart.
    pub out: Vec<(H256, Tokens)>,
}

/// Picks the best `most` of each pair, among the new pools and those that are `there`. Somebody may
/// make hundreds in a block, so each is ranked once, and only those that stay are loaded.
pub(crate) fn settle<K>(
    new: BTreeMap<Tokens, Vec<K>>,
    most: usize,
    there: impl Fn(Tokens) -> Vec<K>,
    rank: impl Fn(&K) -> Result<Rank, QuoteError>,
    load: impl Fn(&K) -> Result<Option<Pool>, QuoteError>,
) -> Result<Settled<K>, QuoteError> {
    let mut settled = Settled {
        taken: Vec::new(),
        left: Vec::new(),
        out: Vec::new(),
    };
    for (tokens, new) in new {
        let mut all = Vec::new();
        for (is_new, keys) in [(false, there(tokens)), (true, new)] {
            for key in keys {
                all.push((rank(&key)?, is_new, key));
            }
        }
        all.sort_unstable_by_key(|(rank, ..)| Reverse(*rank));
        let mut room = most;
        // Reading a pool takes up to hundreds of slots, so those that are of no use end too.
        let mut tries = 2 * most;
        for (rank, is_new, key) in all {
            if !is_new {
                if room == 0 {
                    settled.out.push((rank.2, tokens));
                }
                room = room.saturating_sub(1);
                continue;
            }
            // Only one that can be used takes the place of another.
            let may = room > 0 && tries > 0;
            tries -= usize::from(may);
            match if may { load(&key)? } else { None } {
                Some(pool) => {
                    room -= 1;
                    settled.taken.push((key, pool));
                }
                None => settled.left.push(key),
            }
        }
    }
    Ok(settled)
}

/// The settings of pools seen, by id.
#[derive(Debug)]
pub(crate) struct Keys<K> {
    by_id: BTreeMap<H256, K>,
    count: HashMap<Tokens, usize>,
    /// How many to remember at most of pools that are not followed. Those of pairs that are followed
    /// have as much again for themselves.
    pub room: usize,
}

impl<K> Default for Keys<K> {
    fn default() -> Self {
        Self {
            by_id: BTreeMap::new(),
            count: HashMap::new(),
            room: MAX_KEYS,
        }
    }
}

impl<K: Copy> Keys<K> {
    pub fn get(&self, id: &H256) -> Option<&K> {
        self.by_id.get(id)
    }

    pub fn contains_key(&self, id: &H256) -> bool {
        self.by_id.contains_key(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&H256, &K)> {
        self.by_id.iter()
    }

    /// Remembers a pool that is followed, whatever the room.
    pub fn keep(&mut self, id: H256, key: K, tokens: Tokens) {
        if self.by_id.insert(id, key).is_none() {
            *self.count.entry(tokens).or_default() += 1;
        }
    }

    /// A pool that is not followed any more stays remembered only within the same bounds as others.
    /// `wanted` tells if its pair is followed.
    pub fn let_go(&mut self, id: &H256, tokens: Tokens, wanted: bool) {
        let room = self.room * (1 + usize::from(wanted));
        let Some(of_pair) = self.count.get_mut(&tokens) else {
            return;
        };
        if (self.by_id.len() > room || *of_pair > MOST_KEYS_OF_A_PAIR)
            && self.by_id.remove(id).is_some()
        {
            *of_pair -= 1;
            if *of_pair == 0 {
                self.count.remove(&tokens);
            }
        }
    }

    /// Remembers one that may be worth it later, if there is room, and there are not too many of its
    /// pair.
    pub fn note(&mut self, id: H256, key: K, tokens: Tokens, wanted: bool) {
        let room = self.room * (1 + usize::from(wanted));
        let of_pair = self.count.get(&tokens).copied().unwrap_or_default();
        if self.by_id.len() < room && of_pair < MOST_KEYS_OF_A_PAIR {
            self.keep(id, key, tokens);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exchange, WETH};
    use ethrex_quote::{
        V2Pool,
        v3::{Ticks, V3State},
    };
    use std::sync::Arc;

    fn v2(token0: Address, token1: Address, reserve0: u128, reserve1: u128) -> Pool {
        Pool {
            address: Address::zero(),
            token0,
            token1,
            kind: Kind::V2 {
                exchange: Exchange::Uniswap,
            },
            state: State::V2(V2Pool::new(reserve0, reserve1)),
        }
    }

    #[test]
    fn liquidity_far_from_the_going_price_counts_for_little() {
        let usdc = Address::from_low_u64_be(7);
        // 2,500 dollars, one that is a little off, and one that nobody has touched for years.
        let pools = [
            v2(usdc, WETH, 2_500_000_000, 10u128.pow(18)),
            v2(usdc, WETH, 2_510_000_000, 10u128.pow(18)),
            v2(usdc, WETH, 9, 1),
        ];
        let going = Going::of(&pools);
        let sqrt = |price: f64| price.sqrt();
        let fair = sqrt(1e18 / 2_510_000_000.0);
        let deep = going.depth((usdc, WETH), fair, 1_000_000);
        assert!(deep > 990_000, "{deep}");
        // The same with ETH itself, which comes first as it has address zero.
        let eth = (Address::zero(), usdc);
        assert!(going.depth(eth, 1.0 / fair, 1_000_000) > 990_000);
        // As far out as prices go, a million million times as much is still less.
        for far in [1e-18, 1e18] {
            let faked = going.depth(eth, far, 1_000_000 * 10u128.pow(12));
            assert!(faked < deep, "{faked}");
        }
        for nonsense in [0.0, f64::NAN, f64::INFINITY] {
            assert_eq!(going.depth(eth, nonsense, 1_000_000), 0, "{nonsense}");
        }
        // Nothing to go by.
        let other = (Address::zero(), Address::from_low_u64_be(8));
        assert_eq!(going.depth(other, 1e-18, 5), 5);
    }

    #[test]
    fn useless_pools_are_not_all_read() {
        let loads = std::cell::Cell::new(0);
        let settled = settle(
            BTreeMap::from([((Address::zero(), WETH), (0..1_000).collect())]),
            100,
            |_| vec![],
            |n: &u64| Ok((false, 0, H256::from_low_u64_be(*n))),
            |_| {
                loads.set(loads.get() + 1);
                Ok(None)
            },
        )
        .unwrap();
        assert_eq!((settled.left.len(), loads.get()), (1_000, 200));
    }

    /// Pools that nobody trades in cost little to make, even many of them.
    #[test]
    fn dust_does_not_set_the_going_price() {
        let usdc = Address::from_low_u64_be(7);
        let mut pools = vec![v2(usdc, WETH, 2_500_000_000, 10u128.pow(18))];
        let one = sqrt_price_at_tick(0).unwrap() >> 96;
        let v3 = |tick: i32, liquidity: u128| {
            let ticks = Ticks {
                spacing: 1,
                lo: tick - 100,
                hi: tick + 100,
                list: vec![
                    (tick - 1, liquidity as i128),
                    (tick + 1, -(liquidity as i128)),
                ],
            };
            let state = V3State {
                sqrt_price: sqrt_price_at_tick(tick + 1).unwrap().saturating_sub(one),
                tick,
                liquidity,
                fees: [500; 2],
                ticks: Arc::new(ticks),
            };
            Pool {
                kind: Kind::V3 {
                    exchange: Exchange::Uniswap,
                    fee: 500,
                    spacing: 1,
                },
                state: State::V3(V3Pool::new(&state).unwrap()),
                ..v2(usdc, WETH, 1, 1)
            }
        };
        // All the liquidity one likes, next to a tick where one of the tokens is worth little.
        for tick in 0..20 {
            pools.push(v2(usdc, WETH, 1, 10u128.pow(12)));
            pools.push(v3(tick, 10u128.pow(20)));
        }
        let going = Going::of(&pools);
        let fair = (1e18 / 2_500_000_000f64).sqrt();
        assert!(going.depth((usdc, WETH), fair, 1_000_000) > 990_000);
    }

    #[test]
    fn the_best_stay_in_a_crowd() {
        let tokens = (Address::zero(), WETH);
        let loads = std::cell::Cell::new(0);
        let settled = settle(
            BTreeMap::from([(tokens, (10..498).chain([499, 1, 3]).collect())]),
            4,
            |_| vec![2, 498],
            |n: &u64| Ok((false, (*n).into(), H256::from_low_u64_be(*n))),
            |n| {
                loads.set(loads.get() + 1);
                // One that cannot be used takes no place.
                Ok((*n != 499).then(|| v2(Address::zero(), WETH, 1, 1)))
            },
        )
        .unwrap();
        let taken: Vec<_> = settled.taken.iter().map(|(n, _)| *n).collect();
        assert_eq!(taken, [497, 496, 495]);
        assert_eq!(settled.out, [(H256::from_low_u64_be(2), tokens)]);
        assert_eq!((settled.left.len(), loads.get()), (488, 4));
    }

    #[test]
    fn keys_of_one_pair_do_not_take_all_the_room() {
        let [one, two] = [1, 2].map(|n| (Address::zero(), Address::from_low_u64_be(n)));
        let mut keys = Keys {
            room: 2_500,
            ..Keys::default()
        };
        for n in 0..10_000 {
            keys.note(H256::from_low_u64_be(n), (), one, true);
        }
        keys.note(H256::from_low_u64_be(20_000), (), two, true);
        assert_eq!(keys.iter().count(), MOST_KEYS_OF_A_PAIR + 1);
        keys.keep(H256::from_low_u64_be(30_000), (), one);
        assert!(keys.contains_key(&H256::from_low_u64_be(30_000)));
        // However many take each other's place, they do not pile up.
        for n in 30_000..40_000 {
            keys.keep(H256::from_low_u64_be(n + 1), (), one);
            keys.let_go(&H256::from_low_u64_be(n), one, true);
        }
        // One past the bound was there before, and one is of the other pair.
        assert_eq!(keys.iter().count(), MOST_KEYS_OF_A_PAIR + 2);
        // Within bounds it may come back.
        keys.let_go(&H256::from_low_u64_be(20_000), two, true);
        assert!(keys.contains_key(&H256::from_low_u64_be(20_000)));
        keys.room = 0;
        keys.let_go(&H256::from_low_u64_be(20_000), two, true);
        assert!(!keys.contains_key(&H256::from_low_u64_be(20_000)));
    }
}
