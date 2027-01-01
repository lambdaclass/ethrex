//! Which pools to follow where anybody can make more.

use crate::{Kind, Pool, QuoteError, State, asked::ordered};
use ethrex_common::{Address, H256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The two tokens as the pool has them.
type Tokens = (Address, Address);
/// Usual settings come first, and then depth. The id tells two apart that are as good.
pub(crate) type Rank = (bool, u128, H256);
/// Settings remembered of the pools of a pair that are not followed.
const MOST_KEYS_OF_A_PAIR: usize = 2_000;

/// Square roots of what pairs trade at on the older exchanges, where nobody can add pools at will:
/// of the second token for the first, as [`ordered`] has them.
pub(crate) struct Going(HashMap<Tokens, f64>);

impl Going {
    pub fn of<'a>(pools: impl IntoIterator<Item = &'a Pool>) -> Self {
        let mut prices: HashMap<Tokens, Vec<f64>> = HashMap::new();
        for pool in pools {
            let price = match (&pool.kind, &pool.state) {
                (_, State::V2(state)) => (state.reserve1 as f64 / state.reserve0 as f64).sqrt(),
                (Kind::V3 { .. }, State::V3(state)) if state.liquidity() > Some(0) => {
                    f64::from(state.sqrt_price()) / 2f64.powi(96)
                }
                _ => continue,
            };
            if price.is_finite() && price > 0.0 {
                let tokens = (pool.token0, pool.token1);
                let price = turned(tokens, price);
                prices
                    .entry(ordered(tokens.0, tokens.1))
                    .or_default()
                    .push(price);
            }
        }
        // The one in the middle: a few that nobody trades in do not move it.
        let middle = |mut prices: Vec<f64>| {
            prices.sort_unstable_by(f64::total_cmp);
            prices.get(prices.len() / 2).copied()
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

/// The ranks of the pools that are followed, by pair. Worked out once for each pair that gets new
/// ones, as somebody may make thousands in a block.
#[derive(Default)]
pub(crate) struct Crowd(HashMap<Tokens, BTreeSet<Rank>>);

impl Crowd {
    /// Whether a pool is worth following. Then the one that has to make room, if there are `most`.
    pub fn place(
        &mut self,
        tokens: Tokens,
        rank: Rank,
        most: usize,
        there: impl FnOnce() -> Result<BTreeSet<Rank>, QuoteError>,
    ) -> Result<Option<Option<Rank>>, QuoteError> {
        let there = match self.0.entry(tokens) {
            std::collections::hash_map::Entry::Occupied(there) => there.into_mut(),
            std::collections::hash_map::Entry::Vacant(place) => place.insert(there()?),
        };
        let least = there.first().copied().filter(|_| there.len() >= most);
        Ok(least.is_none_or(|least| least < rank).then_some(least))
    }

    /// Takes in a pool, and lets go of the one that made room.
    pub fn take(&mut self, tokens: Tokens, rank: Rank, least: Option<Rank>) {
        if let Some(there) = self.0.get_mut(&tokens) {
            if let Some(least) = least {
                there.remove(&least);
            }
            there.insert(rank);
        }
    }
}

/// The settings of pools seen, by id.
#[derive(Debug)]
pub(crate) struct Keys<K> {
    by_id: BTreeMap<H256, K>,
    count: HashMap<Tokens, usize>,
}

impl<K> Default for Keys<K> {
    fn default() -> Self {
        Self {
            by_id: BTreeMap::new(),
            count: HashMap::new(),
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

    /// Remembers one that may be worth it later, if there are fewer than `room`, and not too many
    /// of its pair.
    pub fn note(&mut self, id: H256, key: K, tokens: Tokens, room: usize) {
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
    use ethrex_quote::V2Pool;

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
    fn the_best_stay_in_a_crowd() {
        let tokens = (Address::zero(), WETH);
        let rank = |depth: u64| (false, depth.into(), H256::from_low_u64_be(depth));
        let mut crowd = Crowd::default();
        let none = || Ok(BTreeSet::new());
        for depth in [5, 9, 2, 7, 1, 8] {
            if let Some(least) = crowd.place(tokens, rank(depth), 3, none).unwrap() {
                crowd.take(tokens, rank(depth), least);
            }
        }
        let there: Vec<_> = crowd.0[&tokens].iter().map(|rank| rank.1).collect();
        assert_eq!(there, [7, 8, 9]);
    }

    #[test]
    fn keys_of_one_pair_do_not_take_all_the_room() {
        let [one, two] = [1, 2].map(|n| (Address::zero(), Address::from_low_u64_be(n)));
        let mut keys = Keys::default();
        for n in 0..10_000 {
            keys.note(H256::from_low_u64_be(n), (), one, 5_000);
        }
        keys.note(H256::from_low_u64_be(20_000), (), two, 5_000);
        assert_eq!(keys.iter().count(), MOST_KEYS_OF_A_PAIR + 1);
        keys.keep(H256::from_low_u64_be(30_000), (), one);
        assert!(keys.contains_key(&H256::from_low_u64_be(30_000)));
    }
}
