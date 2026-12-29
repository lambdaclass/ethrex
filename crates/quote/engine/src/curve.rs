//! Curve pools for tokens of about equal value.
//!
//! The current factory lists its pools by token pair, so they are found in its storage. Older
//! factories left thousands of pools; the few that still hold much are named here.
//!
//! Left out are pools whose tokens need a price from another contract (staked or lent tokens),
//! grow on their own, or are shares of another pool.

use crate::{
    Kind, Pool, QuoteError, State,
    asked::Pairs,
    hex,
    load::{View, after, index, low, read},
    usable,
};
use ethrex_common::{Address, H160, H256, U256, utils::keccak};
use ethrex_quote::{StablePool, stable::StableState};
use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    sync::Arc,
};

const FACTORY: Address = H160(hex(b"6a8cbed756804b16e05e741edabd5cb544ae21bf"));
const DAI: Address = H160(hex(b"6b175474e89094c44da98b954eedeac495271d0f"));
const USDC: Address = H160(hex(b"a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"));
const USDT: Address = H160(hex(b"dac17f958d2ee523a2206206994597c13d831ec7"));
const CRVUSD: Address = H160(hex(b"f939e0a03fb07f59a73314e73794be0e57ac1b4e"));

/// Pools read per token pair. The busiest pair has 111.
const MAX_LISTED: u64 = 1_000;
const MAX_TOKENS: u64 = 8;
/// A pool this many times smaller than the largest of its pair is not worth following.
const TOO_SMALL: u64 = 10_000;
/// Half of the fee, fixed in the code of all but the first pools.
const HALF: u64 = 5_000_000_000;

/// Factory slots. A list of 2^32 pools comes before each of these.
const POOL_DATA: u64 = (1 << 32) + 4;
const MARKETS: u64 = (2 << 32) + 14;
const MARKET_COUNTS: u64 = (2 << 32) + 15;

/// Which contract a pool runs, and so where it keeps its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// The first pools, such as 3pool.
    First,
    /// Two tokens, from the factory for crvUSD pools.
    Pair,
    /// The current factory.
    Current,
}

/// What never changes about a pool, and what is needed to know when to read the rest again.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub address: Address,
    tokens: Vec<Address>,
    decimals: Vec<u32>,
    layout: Layout,
    /// The amplification is moving with time.
    ramping: bool,
}

impl Source {
    /// The older pools worth following. Elsewhere than on mainnet they are empty.
    pub fn fixed() -> Vec<Self> {
        let pool = |address, tokens: &[(Address, u32)], layout| Self {
            address,
            tokens: tokens.iter().map(|t| t.0).collect(),
            decimals: tokens.iter().map(|t| t.1).collect(),
            layout,
            ramping: false,
        };
        vec![
            pool(
                H160(hex(b"bebc44782c7db0a1a60cb6fe97d0b483032ff1c7")),
                &[(DAI, 18), (USDC, 6), (USDT, 6)],
                Layout::First,
            ),
            pool(
                H160(hex(b"4dece678ceceb27446b35c672dc7d61f30bad69e")),
                &[(USDC, 6), (CRVUSD, 18)],
                Layout::Pair,
            ),
            pool(
                H160(hex(b"390f3595bca2df7d23783dfd126427cceb997bf4")),
                &[(USDT, 6), (CRVUSD, 18)],
                Layout::Pair,
            ),
        ]
    }

    /// Whether the pool can change without a log of its own. The first pools let Curve hand its
    /// fees back to the pool silently.
    pub fn restless(&self) -> bool {
        self.ramping || self.layout == Layout::First
    }

    /// The pool as of a block at `time`. `None` if it is empty.
    pub fn load(&mut self, view: &View, time: u64) -> Result<Option<StablePool>, QuoteError> {
        let slot = |n: u64| read(view, self.address, index(n));
        let n = self.tokens.len() as u64;
        let mut balances = Vec::with_capacity(self.tokens.len());
        let (fees, ramp) = match self.layout {
            Layout::First => {
                let base = keccak(index(1).0);
                for i in 0..n {
                    balances.push(read(view, self.address, after(base, i))?);
                }
                ([slot(2)?, U256::zero(), slot(3)?], 6)
            }
            Layout::Pair => {
                balances.extend([slot(4)?, slot(5)?]);
                ([slot(6)?, U256::zero(), HALF.into()], 9)
            }
            Layout::Current => {
                for i in 0..n {
                    // Without the fees set aside for Curve.
                    balances.push(slot(2 + i)?.saturating_sub(slot(17 + i)?));
                }
                ([slot(10)?, slot(11)?, HALF.into()], 12)
            }
        };
        let ramp = [
            slot(ramp)?,
            slot(ramp + 1)?,
            slot(ramp + 2)?,
            slot(ramp + 3)?,
        ];
        let odd = || QuoteError::Inconsistent(self.address);
        let small = |v: U256| u64::try_from(v).map_err(|_| odd());
        let [first, last, start, end] = ramp.map(small);
        let (first, last, start, end) = (first?, last?, start?, end?);
        let [fee, offpeg, admin_fee] = fees.map(small);
        let state = StableState {
            balances: balances
                .into_iter()
                .map(|b| u128::try_from(b).map_err(|_| odd()))
                .collect::<Result<_, _>>()?,
            rates: self
                .decimals
                .iter()
                .map(|d| ruint::aliases::U256::from(10u8).pow(ruint::aliases::U256::from(36 - d)))
                .collect(),
            amp: amplification(first, last, start, end, time),
            fee: fee?,
            offpeg: offpeg?,
            admin_fee: admin_fee?,
            legacy: self.layout == Layout::First,
        };
        self.ramping = time < end;
        Ok(StablePool::new(state))
    }

    /// Whether two of its tokens are a pair that counts.
    fn trades(&self, counts: impl Fn(Address, Address) -> bool) -> bool {
        let tokens = self.tokens.iter().enumerate();
        tokens
            .flat_map(|(i, a)| self.tokens[i + 1..].iter().map(move |b| (*a, *b)))
            .any(|(a, b)| counts(a, b))
    }

    /// The pool once for each of our pairs it trades.
    pub fn pools(&self, pairs: &[(Address, Address)], pool: &Arc<StablePool>) -> Vec<Pool> {
        let at = |token| self.tokens.iter().position(|t| *t == token);
        pairs
            .iter()
            .filter_map(|(token0, token1)| {
                Some(Pool {
                    address: self.address,
                    token0: *token0,
                    token1: *token1,
                    kind: Kind::Curve {
                        tokens: [at(*token0)?, at(*token1)?],
                    },
                    state: State::Stable(Arc::clone(pool)),
                })
            })
            .collect()
    }

    /// A pool of the current factory. `None` if we cannot follow it exactly.
    fn from_factory(view: &View, address: Address) -> Result<Option<Self>, QuoteError> {
        let data = vyper_mapping(POOL_DATA, H256::from(address));
        let word = |n| read(view, FACTORY, after(data, n));
        let n = word(21)?;
        // A base pool makes this a pool of another pool's shares.
        if !word(0)?.is_zero() || n < 2.into() || n > MAX_TOKENS.into() {
            return Ok(None);
        }
        let (mut tokens, mut decimals) = (Vec::new(), Vec::new());
        for i in 0..n.low_u64() {
            let digits = word(13 + i)?;
            // Any type but zero has a rate of its own.
            if !word(23 + i)?.is_zero() || digits > 18.into() {
                return Ok(None);
            }
            tokens.push(Address::from(H256(low(word(4 + i)?, 160).to_big_endian())));
            decimals.push(digits.low_u32());
        }
        Ok(Some(Self {
            address,
            tokens,
            decimals,
            layout: Layout::Current,
            ramping: false,
        }))
    }
}

/// Curve pools followed so far.
#[derive(Clone, Debug)]
pub(crate) struct Known {
    pub sources: Vec<Source>,
}

impl Default for Known {
    fn default() -> Self {
        Self {
            sources: Source::fixed(),
        }
    }
}

impl Known {
    /// The followed pools that trade one of `pairs`, once for each. `have` holds the pools
    /// followed for other pairs: one pool has one state.
    pub fn listed(
        &mut self,
        view: &View,
        time: u64,
        pairs: &[(Address, Address)],
        have: &[Pool],
    ) -> Result<Vec<Pool>, QuoteError> {
        let mut pools = Vec::new();
        for source in &mut self.sources {
            if !source.trades(|a, b| pairs.contains(&(a.min(b), a.max(b)))) {
                continue;
            }
            let known = have.iter().find_map(|pool| match &pool.state {
                State::Stable(stable) if pool.address == source.address => Some(stable),
                _ => None,
            });
            let stable = match known {
                Some(stable) => Some(Arc::clone(stable)),
                None => usable(source.load(view, time))?.flatten().map(Arc::new),
            };
            if let Some(stable) = stable {
                pools.extend(source.pools(pairs, &stable));
            }
        }
        Ok(pools)
    }

    /// Drops the pools of the factory that trade none of `pairs`.
    pub fn keep(&mut self, pairs: &Pairs) {
        self.sources.retain(|source| {
            source.layout != Layout::Current || source.trades(|a, b| pairs.has(a, b))
        });
    }

    /// Pools of the factory not followed yet that are large enough to matter for one of `pairs`.
    pub fn search(
        &mut self,
        view: &View,
        time: u64,
        pairs: &[(Address, Address)],
        followed: &[Pool],
    ) -> Result<Vec<Pool>, QuoteError> {
        let mut seen: HashMap<Address, Option<(Source, Arc<StablePool>)>> = HashMap::new();
        let mut worthy = BTreeSet::new();
        for pair in pairs {
            let key = H256::from(pair.0) ^ H256::from(pair.1);
            let count = read(view, FACTORY, vyper_mapping(MARKET_COUNTS, key))?;
            let list = vyper_mapping(MARKETS, key);
            let mut sizes = Vec::new();
            for i in 0..count.min(MAX_LISTED.into()).low_u64() {
                let word = read(view, FACTORY, after(list, i))?;
                let address = Address::from(H256(low(word, 160).to_big_endian()));
                if self.sources.iter().any(|s| s.address == address) {
                    continue;
                }
                if let Entry::Vacant(place) = seen.entry(address) {
                    let source = Source::from_factory(view, address)?;
                    place.insert(match source {
                        Some(mut source) => usable(source.load(view, time))?
                            .flatten()
                            .map(|p| (source, Arc::new(p))),
                        None => None,
                    });
                }
                if let Some(Some((_, pool))) = seen.get(&address) {
                    sizes.push((address, pool.size()));
                }
            }
            let ours = followed
                .iter()
                .filter(|p| (p.token0, p.token1) == *pair)
                .filter_map(|p| match &p.state {
                    State::Stable(pool) => Some(pool.size()),
                    _ => None,
                });
            let largest = ours.chain(sizes.iter().map(|s| s.1)).max();
            let floor = largest.unwrap_or_default() / ruint::aliases::U256::from(TOO_SMALL);
            worthy.extend(sizes.iter().filter(|(_, size)| *size >= floor).map(|s| s.0));
        }
        let mut pools = Vec::new();
        for address in worthy {
            if let Some(Some((source, pool))) = seen.remove(&address) {
                pools.extend(source.pools(pairs, &pool));
                self.sources.push(source);
            }
        }
        Ok(pools)
    }
}

/// The amplification moves in a straight line between two times.
fn amplification(first: u64, last: u64, start: u64, end: u64, time: u64) -> u64 {
    if time >= end || start >= end {
        return last;
    }
    let gone = u128::from(time.saturating_sub(start));
    let moved = u128::from(first.abs_diff(last)) * gone / u128::from(end - start);
    let moved = moved as u64;
    if last > first {
        first + moved
    } else {
        first - moved
    }
}

/// Slot of `mapping[key]` in a Vyper contract, which hashes the slot first.
fn vyper_mapping(slot: u64, key: H256) -> H256 {
    keccak([index(slot).0, key.0].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amplification_moves_in_a_line() {
        let up = |time| amplification(100, 200, 1_000, 2_000, time);
        assert_eq!(
            [1_000, 1_255, 1_999, 2_000, 9_000].map(up),
            [100, 125, 199, 200, 200]
        );
        let down = |time| amplification(200, 100, 1_000, 2_000, time);
        assert_eq!([1_000, 1_255, 1_999, 2_000].map(down), [200, 175, 101, 100]);
        assert_eq!(amplification(7, 9, 0, 0, 5), 9);
    }
}
