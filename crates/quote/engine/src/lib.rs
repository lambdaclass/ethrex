//! Keeps native pool quotes current with the node's canonical head.
//!
//! The engine runs inside the node, because EthrexDB allows one process at a time. It follows
//! committed forkchoice updates and never runs on the block validation path. Readers take the
//! latest [`Snapshot`], which is immutable and belongs to exactly one block.
//!
//! A new block only touches the pools its logs bloom names. A swap costs two storage reads,
//! because the pool keeps its tables. Only a pool whose liquidity changed is loaded again.
//!
//! V2 and V3 pools are found in their factories, and so are those of exchanges that run the same
//! code or swap by the same rules. V4 has none, and a pool's id is a hash of its
//! settings. So the engine tries the usual settings, and then learns ids from the events of
//! recent and new blocks. The V4 position manager remembers the settings behind an id.
//!
//! Ekubo is found the same way. Nobody remembers its settings, but the transactions that swap
//! tell them.
//!
//! Curve pools come from the list its factory keeps for each token pair, which is read again
//! now and then, and from a short list of older pools. Fluid's factory numbers its pools.
//!
//! Pools with rules of their own, such as V4 pools whose hooks change swaps, are followed by
//! trying swaps in them.

mod ask;
mod asked;
mod building;
mod convert;
mod crowd;
mod curve;
mod ekubo;
mod feed;
mod find;
mod fluid;
mod load;
mod makers;
mod many;
mod pending;
mod probe;
mod request;
mod still;
mod swap;
mod v4;

use arc_swap::ArcSwapOption;
use ask::{More, NextBlock, next_header};
pub use asked::CORE;
pub use asked::Held;
use asked::{Asked, Pairs};
pub use building::{Building, BuildingQuotes};
use bytes::Bytes;
pub use convert::Converter;
use crowd::{Going, settle};
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::{
    Address, Bloom, BloomInput, H256,
    types::{AccountUpdate, BlockHeader, Log, Receipt},
};
pub use ethrex_quote::{AnyPool, Leg, Route, stream};
use ethrex_quote::{
    Edge, EkuboPool, FluidPool, SampledPool, StablePool, V2Pool, V3Pool, rate, resting_prices,
    route_that_fits,
};
use ethrex_storage::{Store, error::StoreError};
pub use feed::Feed;
use load::View;
pub use makers::{MAKERS, MakerPrices, Venue};
use many::each;
pub use pending::{Ahead, AheadError};
pub use request::{Filled, MakerByRequest, Request, Signed};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use swap::Bench;
pub use swap::{Fallback, Lacks, Order, SWAP_GAS, Swap, SwapError, router};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Blocks walked back to reach the last snapshot before giving up and reloading everything.
const MAX_CATCH_UP: usize = 32;
/// Blocks searched for V4 pools at the start. Pools that trade less often turn up when they do.
const FIRST_SEARCH: usize = 300;
/// Blocks between looks at the factories of Curve and Fluid for new pools: about an hour.
const NEXT_SEARCH: u64 = 300;

/// `keccak("Mint(address,address,int24,int24,uint128,uint256,uint256)")`
const MINT: H256 = H256(hex(
    b"7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde",
));
/// `keccak("Burn(address,int24,int24,uint128,uint256,uint256)")`
const BURN: H256 = H256(hex(
    b"0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c",
));

/// `keccak("Transfer(address,address,uint256)")`
const TRANSFER: H256 = H256(hex(
    b"ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
));

/// V4 uses address zero for ETH itself. Quotes count it as WETH, one for one.
pub const WETH: Address = ethrex_common::H160(hex(b"c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"));

/// The contract that holds every V4 pool.
const V4_MANAGER: Address = ethrex_common::H160(hex(b"000000000004444c5dc75cb358380d2e3de08a90"));

/// Who runs a pool, where several exchanges share its design.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exchange {
    Uniswap,
    Sushi,
    Pancake,
    Lista,
    /// V2 whose pools hold wrapped tokens. The wrappers lend out most of what they are given.
    Ring,
    /// V3 with fees that change every block, by the makers of Aerodrome and Velodrome.
    Slipstream,
}

impl Exchange {
    /// Share of the input its V2 pools keep after the fee, in 1e-4.
    fn keep(self) -> u32 {
        match self {
            Self::Pancake => 9_975,
            _ => 9_970,
        }
    }
}

/// A contract that lists pools by their two tokens, in the mapping at `slot`.
struct Factory {
    exchange: Exchange,
    address: Address,
    slot: u64,
}

const V2_FACTORIES: [Factory; 4] = [
    Factory {
        exchange: Exchange::Uniswap,
        address: ethrex_common::H160(hex(b"5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f")),
        slot: 2,
    },
    Factory {
        exchange: Exchange::Sushi,
        address: ethrex_common::H160(hex(b"c0aee478e3658e2610c5f7a4a2e1777ce9e4f2ac")),
        slot: 3,
    },
    Factory {
        exchange: Exchange::Pancake,
        address: ethrex_common::H160(hex(b"1097053fd2ea711dad45caccc45eff7548fcb362")),
        slot: 2,
    },
    Factory {
        exchange: Exchange::Ring,
        address: ethrex_common::H160(hex(b"eb2a625b704d73e82946d8d026e1f588eed06416")),
        slot: 2,
    },
];

/// Ring's list of wrapped tokens, by the token inside, in the mapping at `WRAPPERS_SLOT`.
const WRAPPERS: Address = ethrex_common::H160(hex(b"7d86394139bf1122e82fdf45bb4e3b038a4464dd"));
const WRAPPERS_SLOT: u64 = 1;
/// Where a V2 pair keeps its first token. The second comes after it.
const PAIR_TOKENS: u64 = 6;

/// The fees each V3 exchange offers, with their tick spacing. Pools are listed by fee.
const TIERS: [(u32, i32); 4] = [(100, 1), (500, 10), (3_000, 60), (10_000, 200)];
const LISTA_TIERS: [(u32, i32); 7] = [
    (1, 1),
    (2, 1),
    (50, 1),
    (100, 1),
    (500, 10),
    (3_000, 60),
    (10_000, 200),
];
const PANCAKE_TIERS: [(u32, i32); 4] = [(100, 1), (500, 10), (2_500, 50), (10_000, 200)];
/// Slipstream lists its pools by tick spacing, whatever their fee.
const SLIPSTREAM_SPACINGS: [i32; 7] = [1, 10, 50, 100, 150, 200, 250];

const V3_FACTORIES: [Factory; 5] = [
    Factory {
        exchange: Exchange::Uniswap,
        address: ethrex_common::H160(hex(b"1f98431c8ad98523631ae4a59f267346ea31f984")),
        slot: 5,
    },
    Factory {
        exchange: Exchange::Sushi,
        address: ethrex_common::H160(hex(b"baceb8ec6b9355dfc0269c18bac9d6e2bdc29c4f")),
        slot: 5,
    },
    Factory {
        exchange: Exchange::Pancake,
        address: ethrex_common::H160(hex(b"0bfbcf9fa4f9c56b0f40a671ad40e0805a091865")),
        slot: 2,
    },
    Factory {
        exchange: Exchange::Lista,
        address: ethrex_common::H160(hex(b"956920f97690bdd76a6a10c7ba931dec14f61169")),
        slot: 5,
    },
    Factory {
        exchange: Exchange::Slipstream,
        address: ethrex_common::H160(hex(b"f4fd2e6c5b60c5b365cd1b96dd6245e6d60414c2")),
        slot: 19,
    },
];

impl Factory {
    /// The pool of two tokens, in order. `tier` tells apart V3 pools of the same tokens.
    fn pool(
        &self,
        view: &View,
        [token0, token1]: [Address; 2],
        tier: Option<u64>,
    ) -> Result<Option<Address>, QuoteError> {
        let mut key = load::mapping(token0.into(), load::index(self.slot));
        key = load::mapping(token1.into(), key);
        if let Some(tier) = tier {
            key = load::mapping(load::index(tier), key);
        }
        let word = load::read(view, self.address, key)?;
        let address = Address::from(H256(word.to_big_endian()));
        Ok(Some(address).filter(|address| !address.is_zero()))
    }

    /// The settings a V3 pool can have here, each with the key it is listed by.
    fn tiers(&self) -> Vec<(u64, Kind)> {
        let kind = |fee, spacing| Kind::V3 {
            exchange: self.exchange,
            fee,
            spacing,
        };
        let by_fee = |tiers: &[(u32, i32)]| {
            let tiers = tiers.iter();
            tiers
                .map(|(fee, spacing)| (u64::from(*fee), kind(*fee, *spacing)))
                .collect()
        };
        match self.exchange {
            Exchange::Uniswap | Exchange::Sushi | Exchange::Ring => by_fee(&TIERS),
            Exchange::Pancake => by_fee(&PANCAKE_TIERS),
            Exchange::Lista => by_fee(&LISTA_TIERS),
            // The fee is asked for later.
            Exchange::Slipstream => SLIPSTREAM_SPACINGS
                .map(|spacing| (u64::from(spacing.unsigned_abs()), kind(0, spacing)))
                .to_vec(),
        }
    }
}

const fn hex<const N: usize>(s: &[u8]) -> [u8; N] {
    const fn digit(c: u8) -> u8 {
        if c <= b'9' { c - b'0' } else { c - b'a' + 10 }
    }
    assert!(s.len() == 2 * N);
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = digit(s[2 * i]) << 4 | digit(s[2 * i + 1]);
        i += 1;
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the node no longer holds the state of block {0}")]
    StateUnavailable(u64),
    #[error("pool {0:#x} has inconsistent storage")]
    Inconsistent(Address),
    #[error("a thread that samples pools panicked")]
    Panicked,
    #[error("cannot run transactions: {0}")]
    Vm(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    V2 {
        exchange: Exchange,
    },
    /// `fee` is what a swap in the next block pays.
    V3 {
        exchange: Exchange,
        fee: u32,
        spacing: i32,
    },
    /// `fee` is the pool's own, without the protocol's.
    V4 {
        id: H256,
        fee: u32,
        spacing: i32,
        hooks: Address,
    },
    /// `fee` in parts of 2^64. A spacing of zero means that the liquidity is over all prices.
    Ekubo {
        id: H256,
        fee: u64,
        spacing: i32,
        extension: Address,
    },
    /// A Curve pool of tokens of about equal value, seen through two of its tokens. `tokens`
    /// says which, as its `exchange` counts them.
    Curve {
        tokens: [usize; 2],
    },
    Fluid {
        fee: u32,
    },
    /// A contract that turns token0 into its own shares, token1, and back (ERC-4626).
    Vault,
    /// A Curve pool followed by trying swaps: of tokens of unequal value, or with rates that
    /// other contracts set. `tokens` as in [`Kind::Curve`].
    CurveTried {
        tokens: [usize; 2],
        unequal: bool,
    },
    /// A Balancer V2 pool. Its vault does the swaps.
    Balancer,
    /// A Maverick V2 pool.
    Maverick,
    /// Turns one token into another at a rate of its own: staking, or Sky's stablecoins.
    Converter(Converter),
    /// Trades its owner's tokens at prices for one block: one of [`MAKERS`].
    Maker,
}

#[derive(Clone, Debug)]
pub enum State {
    V2(V2Pool),
    /// V3 or V4: without hooks they swap the same way.
    V3(V3Pool),
    Ekubo(EkuboPool),
    /// Shared by every pair of the pool.
    Stable(Arc<StablePool>),
    Fluid(Arc<FluidPool>),
    /// Known by what it gave for some inputs. Quotes are close, and exact only at those.
    Sampled(Arc<SampledPool>),
    /// Not known yet. Snapshots hold no such pool.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Pool {
    /// For V4 and Ekubo this is the contract that all their pools share.
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub kind: Kind,
    pub state: State,
}

impl Pool {
    /// What tells a pool of V4 or Ekubo from all others of these. Each has one contract for many.
    pub(crate) fn name(&self) -> Option<H256> {
        match self.kind {
            Kind::V4 { id, .. } => Some(id),
            Kind::Ekubo { id, .. } => Some(ekubo::name(self.address, id)),
            _ => None,
        }
    }

    /// Whose design it is, as the RPC names it.
    pub fn protocol(&self) -> &'static str {
        match self.kind {
            Kind::V2 { exchange } => match exchange {
                Exchange::Sushi => "sushiswap_v2",
                Exchange::Pancake => "pancakeswap_v2",
                Exchange::Ring => "ring_swap",
                _ => "uniswap_v2",
            },
            Kind::V3 { exchange, .. } => match exchange {
                Exchange::Uniswap => "uniswap_v3",
                Exchange::Sushi => "sushiswap_v3",
                Exchange::Pancake => "pancakeswap_v3",
                Exchange::Lista => "lista_v3",
                Exchange::Slipstream => "slipstream",
                Exchange::Ring => "ring_swap",
            },
            Kind::V4 { .. } => "uniswap_v4",
            Kind::Ekubo { .. } if self.address == ekubo::CORE_V2 => "ekubo_v2",
            Kind::Ekubo { .. } => "ekubo_v3",
            Kind::Curve { .. } => "curve_stableswap",
            Kind::Fluid { .. } => "fluid_dex",
            Kind::Vault => "erc4626",
            Kind::Maker => "market_maker",
            Kind::CurveTried { unequal: true, .. } => "curve_unequal",
            Kind::CurveTried { .. } => "curve",
            Kind::Balancer => "balancer_v2",
            Kind::Maverick => "maverick_v2",
            Kind::Converter(how) => how.name(),
        }
    }

    /// Whether the logs in a bloom may be about this pool.
    fn named_in(&self, bloom: &Bloom) -> bool {
        match self.kind {
            Kind::V4 { id, .. } => names(bloom, &id.0),
            _ => names(bloom, self.address.as_bytes()),
        }
    }

    /// What the smallest swap takes in the router, measured on the exchanges' own contracts.
    /// Pools with rules of their own tell theirs with each sample.
    fn gas(&self) -> u32 {
        if matches!(self.state, State::Sampled(_)) {
            return 0;
        }
        match self.kind {
            Kind::V2 {
                exchange: Exchange::Ring,
            } => 135_000,
            Kind::V2 { .. } => 60_000,
            Kind::V3 {
                exchange: Exchange::Slipstream,
                ..
            } => 220_000,
            Kind::V3 { .. } => 75_000,
            Kind::V4 { .. } => 85_000,
            Kind::Ekubo { .. } => 75_000,
            Kind::Curve { .. }
            | Kind::Vault
            | Kind::CurveTried { .. }
            | Kind::Balancer
            | Kind::Maverick
            | Kind::Converter(_)
            | Kind::Maker => 120_000,
            Kind::Fluid { .. } => 190_000,
        }
    }

    /// The pool without where it is, which answers more: its price, the most it takes, and how
    /// much can go in before a price is no longer good.
    pub fn any(&self) -> Option<AnyPool<'_>> {
        Some(match &self.state {
            State::V2(pool) => AnyPool::V2(pool),
            State::V3(pool) => AnyPool::V3(pool),
            State::Ekubo(pool) => AnyPool::Ekubo(pool),
            State::Fluid(pool) => AnyPool::Fluid(pool),
            State::Sampled(pool) => AnyPool::Sampled(pool),
            State::Stable(pool) => {
                let (token0, token1) = self.turned(true)?;
                AnyPool::Stable {
                    pool,
                    token0,
                    token1,
                }
            }
            State::Unknown => return None,
        })
    }

    /// Output for an exact input. `None` if the pool cannot fill it from the loaded ticks.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        match &self.state {
            State::V2(pool) => pool.quote(amount_in, zero_for_one),
            State::V3(pool) => pool.quote(amount_in, zero_for_one),
            State::Ekubo(pool) => pool.quote(amount_in, zero_for_one),
            State::Fluid(pool) => pool.quote(amount_in, zero_for_one),
            State::Sampled(pool) => pool.quote(amount_in, zero_for_one),
            State::Unknown => None,
            State::Stable(pool) => {
                let (from, to) = self.turned(zero_for_one)?;
                pool.quote(amount_in, from, to)
            }
        }
    }

    /// Which tokens of a Curve pool a swap sells and buys.
    fn turned(&self, zero_for_one: bool) -> Option<(usize, usize)> {
        match self.kind {
            Kind::Curve { tokens: [a, b] } | Kind::CurveTried { tokens: [a, b], .. } => {
                Some(if zero_for_one { (a, b) } else { (b, a) })
            }
            _ => None,
        }
    }

    /// Output for an exact input, and this pool after that swap. Never for Fluid, whose lending
    /// contract rounds balances in ways not followed here.
    pub fn swap(&self, amount_in: u128, zero_for_one: bool) -> Option<(u128, Self)> {
        let (out, state) = match &self.state {
            State::V2(pool) => {
                let (out, pool) = pool.swap(amount_in, zero_for_one)?;
                (out, State::V2(pool))
            }
            State::V3(pool) => {
                let (out, pool) = pool.swap(amount_in, zero_for_one)?;
                (out, State::V3(pool))
            }
            State::Ekubo(pool) => {
                let (out, pool) = pool.swap(amount_in, zero_for_one)?;
                (out, State::Ekubo(pool))
            }
            State::Stable(pool) => {
                let (from, to) = self.turned(zero_for_one)?;
                let (out, pool) = pool.swap(amount_in, from, to)?;
                (out, State::Stable(Arc::new(pool)))
            }
            State::Fluid(_) | State::Sampled(_) | State::Unknown => return None,
        };
        Some((
            out,
            Self {
                state,
                ..self.clone()
            },
        ))
    }
}

/// Every pool as of one block.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub number: u64,
    pub hash: H256,
    pub pools: Vec<Pool>,
    /// The number of each token, ETH as WETH. The tokens that any route can go through come
    /// first.
    tokens: HashMap<Address, usize>,
    /// How many those are.
    core: usize,
    /// The two tokens of each pool.
    ends: Vec<[usize; 2]>,
    /// The pools between tokens of the core.
    inner: Vec<usize>,
    /// The pools of each other token.
    outer: HashMap<usize, Vec<usize>>,
    /// Where every route search starts, so that no quote has to work it out: a price for each
    /// token of the core.
    resting: Vec<f64>,
    /// See [`Self::complete`]. The only thing that changes.
    complete: Arc<AtomicBool>,
}

impl Snapshot {
    fn new(number: u64, hash: H256, pools: Vec<Pool>, core: &[Address]) -> Self {
        let mut tokens: HashMap<Address, usize> =
            core.iter().enumerate().map(|(i, t)| (*t, i)).collect();
        let core = tokens.len();
        let mut ends = Vec::with_capacity(pools.len());
        let mut inner = Vec::new();
        let mut outer: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, pool) in pools.iter().enumerate() {
            let sides = [pool.token0, pool.token1].map(|token| {
                let next = tokens.len();
                *tokens.entry(as_erc20(token)).or_insert(next)
            });
            ends.push(sides);
            if sides.iter().all(|token| *token < core) {
                inner.push(i);
            }
            for token in sides.into_iter().filter(|token| *token >= core) {
                outer.entry(token).or_default().push(i);
            }
        }
        let mut snapshot = Self {
            number,
            hash,
            pools,
            tokens,
            core,
            ends,
            inner,
            outer,
            resting: Vec::new(),
            complete: Arc::default(),
        };
        let edges = snapshot.around([None; 2], &[]).map(|(_, edges)| edges);
        snapshot.resting = edges.map_or_else(Vec::new, |edges| resting_prices(&edges));
        snapshot
    }

    /// Whether the engine is done with the block: it found all the pools it could, and tried
    /// those with rules of their own.
    pub fn complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    fn token(&self, token: Address) -> Option<usize> {
        self.tokens.get(&as_erc20(token)).copied()
    }

    /// The pools that a route between two tokens can use, and those pools as the route search
    /// takes them: all of the core, and those that link the two to it or to each other. The two
    /// have the numbers [`Self::near`] gives.
    fn around(
        &self,
        asked: [Option<usize>; 2],
        left_out: &[usize],
    ) -> Option<(Vec<usize>, Vec<Edge<'_>>)> {
        let mut kept = self.inner.clone();
        for (i, token) in asked.iter().enumerate() {
            let Some(token) = token.filter(|token| *token >= self.core) else {
                continue;
            };
            // Pools between two tokens outside the core came with the first.
            let earlier = |t: usize| t >= self.core && asked[..i].contains(&Some(t));
            let links = self.outer.get(&token).into_iter().flatten().copied();
            kept.extend(links.filter(|pool| {
                let other = |t: usize| t < self.core || t == token || asked.contains(&Some(t));
                let ends = self.ends[*pool];
                ends.iter().all(|t| other(*t)) && !ends.iter().any(|t| earlier(*t))
            }));
        }
        kept.retain(|pool| !left_out.contains(pool));
        let edges = kept.iter().map(|pool| {
            let ends = self.ends[*pool].map(|token| self.near(asked, token));
            edge(&self.pools[*pool], ends)
        });
        let edges = edges.collect::<Option<_>>()?;
        Some((kept, edges))
    }

    /// The number of a token among those of one search, which leave no gaps.
    fn near(&self, asked: [Option<usize>; 2], token: usize) -> usize {
        if token < self.core {
            token
        } else {
            self.core + usize::from(asked[0] != Some(token))
        }
    }

    /// The pool giving the most for `amount_in`, and what it gives.
    pub fn best(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
    ) -> Option<(&Pool, u128)> {
        self.pools
            .iter()
            .filter_map(|pool| {
                let pair = (as_erc20(pool.token0), as_erc20(pool.token1));
                let zero_for_one = match (as_erc20(token_in), as_erc20(token_out)) {
                    sides if sides == pair => true,
                    (a, b) if (b, a) == pair => false,
                    _ => return None,
                };
                Some((pool, pool.quote(amount_in, zero_for_one)?))
            })
            .max_by_key(|(_, out)| *out)
    }

    /// The best way to spend `amount_in` over all the pools, through any of their tokens. Each
    /// leg names its pool by index in `pools`. `gas_price` is what a unit of gas costs
    /// in `token_out`.
    pub fn route(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        gas_price: f64,
    ) -> Option<Route> {
        self.route_without(token_in, token_out, amount_in, gas_price, &[])
    }

    /// What a wei is worth in another token at the prices the pools rest at. `None` if no pool
    /// links the two.
    pub fn worth_of_wei(&self, token: Address) -> Option<f64> {
        let (wei, token) = (self.token(WETH)?, self.token(token)?);
        let price = |token: usize| self.resting.get(token).copied().filter(|p| *p > 0.0);
        if let (Some(wei), Some(token)) = (price(wei), price(token)) {
            return Some(wei / token);
        }
        let asked = [Some(token), Some(wei)];
        let (_, edges) = self.around(asked, &[])?;
        let [token, wei] = [token, wei].map(|t| self.near(asked, t));
        rate(&edges, wei, token, &self.resting)
    }

    /// As [`Self::route`], without some of the pools.
    pub fn route_without(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        gas_price: f64,
        left_out: &[usize],
    ) -> Option<Route> {
        let (token_in, token_out) = (self.token(token_in)?, self.token(token_out)?);
        if token_in == token_out {
            return None;
        }
        let asked = [Some(token_in), Some(token_out)];
        let (kept, edges) = self.around(asked, left_out)?;
        let [token_in, token_out] = [token_in, token_out].map(|t| self.near(asked, t));
        let resting = &self.resting;
        let mut route =
            route_that_fits(&edges, token_in, token_out, amount_in, gas_price, resting)?;
        for leg in &mut route.legs {
            leg.pool = kept[leg.pool];
        }
        Some(route)
    }
}

/// A pool as the route search takes it, with the numbers of its tokens.
fn edge(pool: &Pool, [token0, token1]: [usize; 2]) -> Option<Edge<'_>> {
    Some(Edge {
        pool: pool.any()?,
        token0,
        token1,
        gas: pool.gas(),
    })
}

/// What one update did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Update {
    /// Pools whose price or reserves were read again.
    pub moved: usize,
    /// Pools loaded from scratch.
    pub loaded: usize,
    /// V4, Curve and Fluid pools seen for the first time.
    pub found: usize,
    /// Pools with rules of their own whose curves were taken again.
    pub sampled: usize,
}

pub struct QuoteEngine {
    store: Store,
    /// The pairs always followed.
    pairs: Vec<(Address, Address)>,
    /// The tokens that any route can go through.
    core: Vec<Address>,
    /// Whether other tokens are followed when asked for, and how many at a time.
    any: bool,
    max_asked: usize,
    asked: Mutex<Asked>,
    current: ArcSwapOption<Snapshot>,
    changes: watch::Sender<()>,
    /// Pools found so far. Held while updating, so two updates cannot publish out of order.
    known: Mutex<Known>,
    /// Where tokens keep what test transactions need, by token and question.
    slots: Mutex<HashMap<(Address, Bytes), H256>>,
    /// The pools with the makers priced last.
    makers: ArcSwapOption<Ahead>,
    /// Which contracts of the makers' feed traded when tried.
    traded: Mutex<makers::Traded>,
    /// The maker to ask for signed orders.
    requested: OnceLock<Box<dyn MakerByRequest>>,
    /// The last look at the mempool.
    ahead: Mutex<Option<Look>>,
    /// Whether blocks that the node builds are followed.
    followed: AtomicBool,
    /// What it takes to follow them from the snapshot next to it, while `known` is in use.
    trial: ArcSwapOption<(Arc<Snapshot>, Known)>,
}

/// The mempool as of a moment, on top of a snapshot.
struct Look {
    at: Instant,
    base: Arc<Snapshot>,
    ahead: Arc<Ahead>,
}

#[derive(Default)]
struct Known {
    /// Every pair followed, those asked for too.
    pairs: Pairs,
    v4: v4::Known,
    ekubo: ekubo::Known,
    curve: curve::Known,
    fluid: fluid::Known,
    probed: probe::Known,
    traded: find::Traded,
    /// Block of the last look at the factories of Curve and Fluid.
    searched: Option<u64>,
    learned: still::Learned,
}

impl Known {
    /// A pool that is not followed any more does not stay remembered past the bounds.
    fn let_go(&mut self, pool: &Pool) {
        let tokens = (pool.token0, pool.token1);
        let wanted = self.pairs.has(tokens.0, tokens.1);
        match (&pool.kind, pool.name()) {
            (Kind::Ekubo { .. }, Some(name)) => self.ekubo.keys.let_go(&name, tokens, wanted),
            (_, Some(name)) => self.v4.keys.let_go(&name, tokens, wanted),
            _ => {}
        }
    }

    /// A copy to follow pools through blocks that may never land, without what that does not
    /// need. What it learns on the way is not known of the chain, so it must not come back.
    fn for_trial_on(&self, snapshot: &Snapshot) -> Self {
        let mut trial = self.for_trial();
        // The curves of the others are of an earlier block until they have been tried again.
        trial.probed.keep_only(&snapshot.pools);
        trial
    }

    fn for_trial(&self) -> Self {
        Self {
            pairs: self.pairs.clone(),
            v4: v4::Known::default(),
            ekubo: ekubo::Known::default(),
            curve: self.curve.clone(),
            fluid: self.fluid.clone(),
            probed: self.probed.clone(),
            traded: find::Traded::default(),
            searched: self.searched,
            learned: self.learned.clone(),
        }
    }

    /// Looks for the pools of some pairs that have rules of their own.
    fn find_probed(&mut self, next: &mut NextBlock, pairs: &[(Address, Address)]) {
        self.probed.find_vaults(next, pairs);
        self.probed.find_converters(pairs);
        let followed = |pool| self.curve.sources.iter().any(|s| s.address == pool);
        self.probed.find_pools(next, pairs, followed, &self.traded);
    }
}

impl QuoteEngine {
    /// An engine for any token: it follows [`CORE`] and some pairs always, and other tokens once
    /// they are asked for with [`Self::follow_tokens`].
    pub fn for_any_token(store: Store, pairs: &[(Address, Address)]) -> Self {
        let mut core: Vec<Address> = CORE.to_vec();
        core.extend(pairs.iter().flat_map(|(a, b)| [as_erc20(*a), as_erc20(*b)]));
        core.sort_unstable();
        core.dedup();
        let tokens = core.iter().enumerate();
        let pairs: Vec<_> = tokens
            .flat_map(|(i, a)| core[i + 1..].iter().map(move |b| (*a, *b)))
            .collect();
        let mut engine = Self::new(store, &pairs);
        engine.any = true;
        let known = engine.known.get_mut().unwrap_or_else(|e| e.into_inner());
        known.probed.extra = asked::EXTRA_TRIED;
        engine
    }

    /// Follows at most this many tokens and pairs besides those it always does.
    pub fn with_at_most(mut self, tokens: usize) -> Self {
        self.max_asked = tokens;
        self
    }

    /// Keeps the settings of at most this many Ekubo pools that it does not follow.
    pub fn with_keys(mut self, keys: usize) -> Self {
        let known = self.known.get_mut().unwrap_or_else(|e| e.into_inner());
        known.ekubo.keys.room = keys;
        self
    }

    /// An engine for the pools of each token pair. It has no snapshot until the first
    /// successful [`Self::update`].
    pub fn new(store: Store, pairs: &[(Address, Address)]) -> Self {
        let mut pairs: Vec<_> = pairs
            .iter()
            .map(|(a, b)| (as_erc20(*a), as_erc20(*b)))
            .map(|(a, b)| (a.min(b), a.max(b)))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        let mut core: Vec<Address> = pairs.iter().flat_map(|(a, b)| [*a, *b]).collect();
        core.sort_unstable();
        core.dedup();
        let known = Known {
            pairs: Pairs::new(&pairs),
            ..Known::default()
        };
        Self {
            store,
            pairs,
            core,
            any: false,
            max_asked: asked::most(),
            asked: Mutex::default(),
            current: ArcSwapOption::empty(),
            makers: ArcSwapOption::empty(),
            traded: Mutex::default(),
            requested: OnceLock::new(),
            changes: watch::Sender::default(),
            known: Mutex::new(known),
            slots: Mutex::default(),
            ahead: Mutex::default(),
            followed: AtomicBool::new(false),
            trial: ArcSwapOption::empty(),
        }
    }

    /// The latest snapshot. It names its block, which trails the head until the next update
    /// and while the node lacks the head's state.
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.current.load_full()
    }

    /// Tells when there is a new snapshot, or the last one is complete. A block can bring two:
    /// first with the pools that are quick to follow, then with all.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// The header of a snapshot's block.
    fn header(&self, snapshot: &Snapshot) -> Result<BlockHeader, QuoteError> {
        self.store
            .get_block_header_by_hash(snapshot.hash)?
            .ok_or(QuoteError::StateUnavailable(snapshot.number))
    }

    fn publish(&self, snapshot: &Arc<Snapshot>) {
        self.current.store(Some(Arc::clone(snapshot)));
        self.changes.send_replace(());
    }

    /// Brings the snapshot to the canonical head. On error the old snapshot stays; it still
    /// names the block it belongs to.
    pub fn update(&self) -> Result<Update, QuoteError> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.bring_up(&mut known)?;
        if let Some(snapshot) = self.snapshot() {
            self.ready_for_builder(&snapshot, &mut known)?;
        }
        Ok(done)
    }

    /// Has ready what a block built on a snapshot will need: now, and not when it comes.
    fn ready_for_builder(
        &self,
        snapshot: &Arc<Snapshot>,
        known: &mut Known,
    ) -> Result<(), QuoteError> {
        if !self.followed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let header = self.header(snapshot)?;
        self.learn(&header, snapshot, known)?;
        let trial = known.for_trial_on(snapshot);
        self.trial
            .store(Some(Arc::new((Arc::clone(snapshot), trial))));
        Ok(())
    }

    fn bring_up(&self, known: &mut Known) -> Result<Update, QuoteError> {
        let old = self.current.load_full();
        let (_, head) = self.store.canonical_head_snapshot();
        let hash = head.hash();
        if old.as_ref().is_some_and(|old| old.hash == hash) {
            return Ok(Update::default());
        }
        let recent = match old {
            Some(ref old) => self.blocks_since(old, &head)?.map(|blocks| (old, blocks)),
            None => None,
        };
        let Some((old, blocks)) = recent else {
            let curve = known.curve.clone();
            let loaded = load_all(&self.store, &self.core, &head, known);
            if loaded.is_err() {
                // As in `follow`.
                known.curve = curve;
            }
            let snapshot = loaded?;
            let loaded = snapshot.pools.len();
            let snapshot = Arc::new(snapshot);
            self.publish(&snapshot);
            let depth = if old.is_none() {
                FIRST_SEARCH
            } else {
                MAX_CATCH_UP
            };
            let (found, sampled) =
                self.discover(&snapshot, &self.last_blocks(&head, depth)?, known)?;
            return Ok(Update {
                loaded,
                found,
                sampled,
                ..Update::default()
            });
        };
        let view = view_at(&self.store, &head)?;
        let mut next = NextBlock::after(&self.store, &head)?;
        let more = || NextBlock::after(&self.store, &head);
        let (pools, mut done) =
            self.follow(&old.pools, &blocks, &view, &mut next, Some(&more), known)?;
        let snapshot = Arc::new(Snapshot::new(head.number, hash, pools, &self.core));
        self.publish(&snapshot);
        self.ready_for_builder(&snapshot, known)?;
        // Only now, so that looking for new pools never holds back the known ones.
        (done.found, done.sampled) = self.discover(&snapshot, &blocks, known)?;
        Ok(done)
    }

    /// The pools after some blocks, or some transactions, from what they were before. `view` is
    /// the state then, and `next` answers on top of it. `more` lets it ask on several threads.
    fn follow(
        &self,
        old: &[Pool],
        blocks: &[Block],
        view: &View,
        next: &mut NextBlock,
        more: Option<More>,
        known: &mut Known,
    ) -> Result<(Vec<Pool>, Update), QuoteError> {
        // What is noted of Curve's pools belongs to the pools that come out. Without those, the next
        // try starts from the old ones.
        let curve = known.curve.clone();
        let followed = self.follow_on(old, blocks, view, next, more, known);
        if followed.is_err() {
            known.curve = curve;
        }
        followed
    }

    fn follow_on(
        &self,
        old: &[Pool],
        blocks: &[Block],
        view: &View,
        next: &mut NextBlock,
        more: Option<More>,
        known: &mut Known,
    ) -> Result<(Vec<Pool>, Update), QuoteError> {
        let mut done = Update::default();
        let mut pools = old.to_vec();
        // The bloom of a full block has most pools in it. Receipts tell which it is about.
        let told = self.told(blocks)?;
        let touched = |on_bloom: &dyn Fn(&Bloom) -> bool, on_told: &dyn Fn(&Told) -> bool| {
            let mut all = blocks.iter().zip(&told);
            all.any(|(block, told)| match told {
                Some(told) => on_told(told),
                None => on_bloom(&block.bloom),
            })
        };
        let resized = Self::resized(blocks, &told, &pools);
        for (i, pool) in pools.iter_mut().enumerate() {
            if !touched(&|bloom| pool.named_in(bloom), &|told| told.names(pool)) {
                continue;
            }
            pool.state = match &pool.state {
                // Below: Curve once for all pairs of a pool, Fluid every block, and sampled pools
                // where something changed.
                State::Stable(_) | State::Fluid(_) | State::Sampled(_) | State::Unknown => continue,
                State::V3(v3) => {
                    let place = load::Place::new(pool.address, pool.kind);
                    let now = load::price(view, &place)?;
                    let moved = (!resized.contains(&i) && now.fees == v3.fees())
                        .then(|| v3.moved_to(now.sqrt_price, now.tick, now.liquidity))
                        .flatten();
                    if moved.is_some() {
                        done.moved += 1;
                    } else {
                        done.loaded += 1;
                    }
                    match moved {
                        Some(v3) => State::V3(v3),
                        None => usable(load::v3(view, &place))?.map_or(State::Unknown, State::V3),
                    }
                }
                State::Ekubo(old) => {
                    let Kind::Ekubo {
                        id,
                        fee,
                        spacing,
                        extension,
                    } = pool.kind
                    else {
                        continue;
                    };
                    let (price, tick, liquidity) = ekubo::price(view, pool.address, id)?;
                    let moved = (!resized.contains(&i))
                        .then(|| old.moved_to(price, tick, liquidity))
                        .flatten();
                    if let Some(moved) = moved {
                        // Its contract logs for all its pools, so most did not move.
                        done.moved += usize::from(moved.sqrt_price() != old.sqrt_price());
                        State::Ekubo(moved)
                    } else {
                        done.loaded += 1;
                        let pool = ekubo::load(view, pool.address, id, (extension, fee, spacing));
                        usable(pool)?.flatten().map_or(State::Unknown, State::Ekubo)
                    }
                }
                State::V2(_) => {
                    done.moved += 1;
                    let Kind::V2 { exchange } = pool.kind else {
                        continue;
                    };
                    State::V2(load::v2(view, pool.address, exchange)?)
                }
            };
        }
        for source in &mut known.curve.sources {
            let address = source.address;
            let named = touched(&|bloom| names(bloom, address.as_bytes()), &|told| {
                told.accounts.contains(&address)
            });
            if !source.restless() && !named {
                continue;
            }
            let stable = usable(source.load(view, next.time()))?.flatten();
            let Some(stable) = stable.map(Arc::new) else {
                pools.retain(|pool| pool.address != source.address);
                continue;
            };
            done.moved += 1;
            let mut followed = false;
            for pool in pools.iter_mut().filter(|p| p.address == source.address) {
                pool.state = State::Stable(Arc::clone(&stable));
                followed = true;
            }
            if !followed {
                pools.extend(source.pools(known.pairs.list(), &stable));
            }
        }
        set_fees(next, &mut pools, more)?;
        set_limits(next, view, &mut pools)?;
        // Fluid and sampled pools come back below. Unknown now are those that cannot be used.
        pools.retain(|pool| {
            if matches!(pool.state, State::Unknown) {
                known.let_go(pool);
            }
            !matches!(
                pool.state,
                State::Fluid(_) | State::Sampled(_) | State::Unknown
            )
        });
        let same_block = blocks.iter().all(|block| block.logs.is_some()) && next.on_time();
        // Blocks with logs of their own are not on the chain.
        let block = blocks.first().filter(|block| block.logs.is_none());
        let at = block.map(|block| block.hash);
        pools.extend(known.probed.settled(view, same_block, at)?);
        let fluid = known.fluid.load(next, view, more)?;
        done.moved += fluid.len();
        pools.extend(fluid);
        Ok((pools, done))
    }

    /// The blocks after `old` up to `head`, or `None` if `head` does not descend from it closely
    /// enough.
    fn blocks_since(
        &self,
        old: &Snapshot,
        head: &BlockHeader,
    ) -> Result<Option<Vec<Block>>, QuoteError> {
        let mut blocks = vec![Block::from(head)];
        let mut parent = head.parent_hash;
        while parent != old.hash {
            if blocks.len() == MAX_CATCH_UP {
                return Ok(None);
            }
            match self.store.get_block_header_by_hash(parent)? {
                Some(header) if header.number > old.number => {
                    blocks.push(Block::from(&header));
                    parent = header.parent_hash;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(blocks))
    }

    /// Pools whose liquidity changed in `blocks`. Without receipts, every pool the block touched
    /// counts, if anybody's liquidity did.
    fn resized(blocks: &[Block], told: &[Option<Told>], pools: &[Pool]) -> HashSet<usize> {
        let mut resized = HashSet::new();
        for (block, told) in blocks.iter().zip(told) {
            let told = match (told, &block.logs) {
                (Some(told), _) => told,
                (None, Some(logs)) => &Told::new(logs),
                (None, None) => {
                    let any = SIZE_EVENTS.iter().any(|kind| names(&block.bloom, &kind.0));
                    let touched = |i: &usize| any && pools[*i].named_in(&block.bloom);
                    resized.extend((0..pools.len()).filter(touched));
                    continue;
                }
            };
            if !told.resized.is_empty() {
                resized.extend((0..pools.len()).filter(|i| told.resizes(&pools[*i])));
            }
        }
        resized
    }

    /// What blocks of the chain say. `None` for those without receipts, and for those with logs of
    /// their own: what changed in them is known better already.
    fn told(&self, blocks: &[Block]) -> Result<Vec<Option<Told>>, QuoteError> {
        let told = |block: &Block| {
            if block.logs.is_some() {
                return Ok(None);
            }
            let receipts = self.store.get_receipts_for_block_sync(&block.hash)?;
            let logs = receipts.iter().flat_map(|receipt| &receipt.logs);
            Ok((!receipts.is_empty()).then(|| Told::new(logs)))
        };
        blocks.iter().map(told).collect()
    }

    /// Up to `depth` blocks ending at `head`.
    fn last_blocks(&self, head: &BlockHeader, depth: usize) -> Result<Vec<Block>, QuoteError> {
        let mut blocks = vec![Block::from(head)];
        let mut parent = head.parent_hash;
        while blocks.len() < depth
            && let Some(header) = self.store.get_block_header_by_hash(parent)?
        {
            blocks.push(Block::from(&header));
            parent = header.parent_hash;
        }
        Ok(blocks)
    }

    /// Looks in `blocks` for V4 pools not seen before, and now and then in the
    /// factories of Curve and Fluid. Adds those of our pairs to the snapshot. Then samples
    /// the pools with rules of their own that need it. Returns how many of each.
    fn discover(
        &self,
        snapshot: &Snapshot,
        blocks: &[Block],
        known: &mut Known,
    ) -> Result<(usize, usize), QuoteError> {
        let mut found: Vec<Pool> = Vec::new();
        let mut dropped = HashSet::new();
        let ids = snapshot.pools.iter().filter_map(Pool::name);
        let mut present: HashSet<H256> = ids.collect();
        let mut new_v4: BTreeMap<_, Vec<v4::Key>> = BTreeMap::new();
        let mut new_ekubo: BTreeMap<_, Vec<ekubo::Key>> = BTreeMap::new();
        let mut view = None;
        let since = |searched: u64| snapshot.number.abs_diff(searched);
        if known.searched.is_none_or(|n| since(n) >= NEXT_SEARCH) {
            let header = self.header(snapshot)?;
            let view = view.insert(view_at(&self.store, &header)?);
            let time = next_header(&header).timestamp;
            found = known
                .curve
                .search(view, time, &self.pairs, &snapshot.pools)?;
            let mut next = NextBlock::after(&self.store, &header)?;
            found.extend(known.fluid.search(&mut next, view, &known.pairs)?);
            known.find_probed(&mut next, &self.pairs);
            known.searched = Some(snapshot.number);
        }
        for block in blocks {
            let singletons = [V4_MANAGER, ekubo::CORE, ekubo::CORE_V2, find::BALANCER];
            if !singletons.iter().any(|a| names(&block.bloom, a.as_bytes())) {
                continue;
            }
            let receipts = self.store.get_receipts_for_block_sync(&block.hash)?;
            let mut keys = self.new_ekubo(block, &receipts, &mut known.ekubo)?;
            // Pools that a reorg took away and a later block brought back, and those that had to make
            // room and may be worth it now.
            for id in receipts
                .iter()
                .flat_map(|r| &r.logs)
                .filter_map(ekubo::named_in)
            {
                if !present.contains(&id)
                    && let Some(key) = known.ekubo.keys.get(&id)
                    && key.wanted(&known.pairs)
                {
                    keys.insert(id, *key);
                }
            }
            for (id, key) in keys {
                if !key.plain() || !present.insert(id) {
                    continue;
                }
                let tokens = key.tokens();
                if !key.wanted(&known.pairs) {
                    if self.any {
                        known.ekubo.keys.note(id, key, tokens, false);
                    }
                    continue;
                }
                new_ekubo.entry(tokens).or_default().push(key);
            }
            for log in receipts.iter().flat_map(|receipt| &receipt.logs) {
                if let Some((pool, tokens, kind)) = known
                    .traded
                    .note(log, self.any, |a, b| known.pairs.has(a, b))
                    && known.pairs.has(tokens[0], tokens[1])
                {
                    known.probed.add(pool, tokens, kind);
                }
                let Some(id) = v4::pool_in(log).filter(|id| !present.contains(id)) else {
                    continue;
                };
                let old = known.v4.keys.get(&id).copied();
                if old.is_some_and(|key| !key.wanted(&known.pairs) || !key.plain()) {
                    continue;
                }
                let told = v4::Key::from_initialize(log);
                if old.is_none() && told.is_none() && !known.v4.worth_a_look(id) {
                    continue;
                }
                let view = match &view {
                    Some(view) => view,
                    None => {
                        let header = self.header(snapshot)?;
                        view.insert(view_at(&self.store, &header)?)
                    }
                };
                // Blocks come newest first, so the log that describes a pool can come last.
                let key = match old.or(told) {
                    Some(key) => Some(key),
                    None => v4::Key::from_position_manager(view, id)?,
                };
                let Some(key) = key.filter(|key| key.id() == id) else {
                    continue;
                };
                let (wanted, tokens) = (key.wanted(&known.pairs), key.tokens());
                // Somebody may ask for its tokens later. Those of our pairs have room of their own.
                if wanted || self.any {
                    known.v4.keys.note(id, key, tokens, wanted);
                }
                if !wanted {
                    continue;
                }
                if !key.plain() {
                    let (address, tokens, kind) = key.describe();
                    known.probed.add(address, tokens, kind);
                    continue;
                }
                // All logs are looked at on the same state, so once is enough.
                present.insert(id);
                new_v4.entry(tokens).or_default().push(key);
            }
        }
        // With too many of a pair, they take the place of lesser ones or none.
        if !new_v4.is_empty() || !new_ekubo.is_empty() {
            let view = match &view {
                Some(view) => view,
                None => view.insert(view_at(&self.store, &self.header(snapshot)?)?),
            };
            let going = Going::of(&snapshot.pools);
            let of = |tokens| {
                let pools = snapshot.pools.iter();
                pools.filter(move |pool| (pool.token0, pool.token1) == tokens)
            };
            let settled = settle(
                new_v4,
                v4::MOST_OF_A_PAIR,
                |tokens| {
                    let plain = of(tokens).filter(|pool| matches!(pool.state, State::V3(_)));
                    plain.filter_map(v4::Key::of).collect()
                },
                |key| key.rank(view, &going),
                |key| Ok(usable(key.load(view))?.flatten()),
            )?;
            for (key, pool) in settled.taken {
                // Whatever the room: without them it would be gone after a reload.
                known.v4.keys.keep(key.id(), key, key.tokens());
                found.push(pool);
            }
            for (id, tokens) in settled.out {
                known.v4.keys.let_go(&id, tokens, true);
                dropped.insert(id);
            }
            let keys = &known.ekubo.keys;
            let settled = settle(
                new_ekubo,
                ekubo::MOST_OF_A_PAIR,
                |tokens| {
                    let ours = of(tokens).filter(|pool| matches!(pool.kind, Kind::Ekubo { .. }));
                    ours.filter_map(|pool| keys.get(&pool.name()?).copied())
                        .collect()
                },
                |key| key.rank(view, &going),
                |key| Ok(usable(key.load(view))?.flatten()),
            )?;
            for (key, pool) in settled.taken {
                // Whatever the room: a pool without one could be taken twice, and counts nowhere.
                known.ekubo.keys.keep(key.name(), key, key.tokens());
                found.push(pool);
            }
            for (name, tokens) in settled.out {
                known.ekubo.keys.let_go(&name, tokens, true);
                dropped.insert(name);
            }
            for key in settled.left {
                known.ekubo.keys.note(key.name(), key, key.tokens(), true);
            }
        }
        let count = found.len();
        let mut sampled = 0;
        if known.probed.waiting() {
            let header = self.header(snapshot)?;
            let view = match &view {
                Some(view) => view,
                None => view.insert(view_at(&self.store, &header)?),
            };
            let bench = Bench::new(self, &header)?;
            let mut next = NextBlock::after(&self.store, &header)?;
            let probed = &mut known.probed;
            let fresh = probed.refresh(&bench, &mut next, view, snapshot, false)?;
            sampled = fresh.len();
            found.extend(fresh);
        }
        // Some may have made room for others.
        let stay = snapshot.pools.iter().all(|pool| known.probed.has(pool));
        if found.is_empty() && stay {
            snapshot.complete.store(true, Ordering::Release);
            self.changes.send_replace(());
        } else {
            let mut pools = snapshot.pools.clone();
            pools.extend(found);
            // Pools that made room.
            pools.retain(|pool| {
                known.probed.has(pool) && pool.name().is_none_or(|name| !dropped.contains(&name))
            });
            let snapshot = Snapshot::new(snapshot.number, snapshot.hash, pools, &self.core);
            snapshot.complete.store(true, Ordering::Release);
            self.publish(&Arc::new(snapshot));
        }
        Ok((count, sampled))
    }

    /// The Ekubo pools in a block that are not known yet and whose settings show.
    fn new_ekubo(
        &self,
        block: &Block,
        receipts: &[Receipt],
        known: &mut ekubo::Known,
    ) -> Result<BTreeMap<H256, ekubo::Key>, QuoteError> {
        let mut keys = BTreeMap::new();
        let mut body = None;
        let mut hashes = ekubo::MOST_HASHES;
        for (i, receipt) in receipts.iter().enumerate() {
            let mut told = None;
            for log in &receipt.logs {
                let Some(id) = known.new_id(log).filter(|id| !keys.contains_key(id)) else {
                    continue;
                };
                if let Some(key) = ekubo::Key::from_initialized(log) {
                    keys.insert(id, key);
                    continue;
                }
                if told.is_none() {
                    let body = match &body {
                        Some(body) => body,
                        None => body.insert(self.store.get_block_body_by_hash_sync(block.hash)?),
                    };
                    let transaction = body.as_ref().and_then(|body| body.transactions.get(i));
                    let moved = receipt.logs.iter().filter(|log| {
                        log.topics.first() == Some(&TRANSFER) && log.topics.len() == 3
                    });
                    let tokens: Vec<_> = moved.map(|log| log.address).collect();
                    let data = transaction.map(|t| t.data().as_ref()).unwrap_or_default();
                    told = Some(ekubo::Told::new(data, &tokens, &mut hashes));
                }
                let key = told.as_ref().and_then(|told| told.get(id));
                keys.extend(key.map(|key| (id, key)));
            }
        }
        Ok(keys)
    }

    /// Follows the canonical head until cancelled.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        let mut commits = self.store.canonical_commit_changes();
        // Load the current head now rather than at the next block.
        commits.mark_changed();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = commits.changed() => if changed.is_err() { return },
            }
            let engine = Arc::clone(&self);
            match tokio::task::spawn_blocking(move || engine.update()).await {
                Ok(Ok(done)) => debug!(?done, "Quote pools updated"),
                // Normal while syncing.
                Ok(Err(error @ QuoteError::StateUnavailable(_))) => debug!(%error, "No quotes yet"),
                Ok(Err(error)) => warn!(%error, "Quote pools not updated"),
                Err(error) => warn!(%error, "Quote update task failed"),
            }
        }
    }
}

/// What an update needs to know about one block.
struct Block {
    hash: H256,
    bloom: Bloom,
    /// For transactions not in a block yet. A block has them in its receipts.
    logs: Option<Vec<Log>>,
}

/// Events of liquidity that came or went.
const SIZE_EVENTS: [H256; 5] = [
    MINT,
    BURN,
    v4::MODIFY_LIQUIDITY,
    ekubo::POSITION_UPDATED,
    ekubo::POSITION_UPDATED_V2,
];

/// What logs are about.
#[derive(Default)]
struct Told {
    accounts: HashSet<Address>,
    /// Pools that share a contract.
    ids: HashSet<H256>,
    /// Pools whose liquidity changed: their contract, and their id or zero.
    resized: HashSet<(Address, H256)>,
}

impl Told {
    fn new<'a>(logs: impl IntoIterator<Item = &'a Log>) -> Self {
        let mut told = Self::default();
        for log in logs {
            told.accounts.insert(log.address);
            let id = if log.address == V4_MANAGER {
                log.topics.get(1).copied()
            } else {
                ekubo::pool_in(log)
            };
            told.ids.extend(id);
            if log
                .topics
                .first()
                .is_some_and(|kind| SIZE_EVENTS.contains(kind))
            {
                told.resized.insert((log.address, id.unwrap_or_default()));
            }
        }
        told
    }

    fn names(&self, pool: &Pool) -> bool {
        match pool.kind {
            Kind::V4 { id, .. } | Kind::Ekubo { id, .. } => self.ids.contains(&id),
            _ => self.accounts.contains(&pool.address),
        }
    }

    fn resizes(&self, pool: &Pool) -> bool {
        let id = match pool.kind {
            Kind::V4 { id, .. } | Kind::Ekubo { id, .. } => id,
            _ => H256::zero(),
        };
        self.resized.contains(&(pool.address, id))
    }
}

impl From<&BlockHeader> for Block {
    fn from(header: &BlockHeader) -> Self {
        Self {
            hash: header.hash(),
            bloom: header.logs_bloom,
            logs: None,
        }
    }
}

/// Leaves out a pool whose storage makes no sense, so that it does not hold back the others.
fn usable<T>(pool: Result<T, QuoteError>) -> Result<Option<T>, QuoteError> {
    match pool {
        Err(error @ QuoteError::Inconsistent(_)) => {
            warn!(%error, "Pool left out");
            Ok(None)
        }
        pool => pool.map(Some),
    }
}

/// WETH for ETH, any other token as it is.
fn as_erc20(token: Address) -> Address {
    if token.is_zero() { WETH } else { token }
}

/// Whether a logs bloom may contain an address or topic.
fn names(bloom: &Bloom, item: &[u8]) -> bool {
    bloom.contains_input(BloomInput::Raw(item))
}

/// The state of a block for running contracts, all read from one database snapshot. For a recent
/// head it is the one that `eth_call` and the other quotes read through, with what they have read
/// so far. A block that lands meanwhile cannot take the state away.
fn pinned(store: &Store, header: &BlockHeader) -> Result<StoreVmDatabase, QuoteError> {
    let view = store
        .state_view(header.state_root)?
        .ok_or(QuoteError::StateUnavailable(header.number))?;
    Ok(StoreVmDatabase::from_state_view(
        store.clone(),
        header.clone(),
        Arc::new(view),
    ))
}

/// As [`pinned`], but not shared with anybody. What is read through the shared one stays in
/// memory for the RPC methods too, and what a block nobody has proposed reads is not for them.
fn pinned_apart(store: &Store, header: &BlockHeader) -> Result<StoreVmDatabase, QuoteError> {
    let view = store
        .unshared_state_view(header.state_root)?
        .ok_or(QuoteError::StateUnavailable(header.number))?;
    Ok(StoreVmDatabase::from_state_view(
        store.clone(),
        header.clone(),
        Arc::new(view),
    ))
}

fn view_at(store: &Store, header: &BlockHeader) -> Result<View, QuoteError> {
    view_with(store, header, &[])
}

/// The state of a block with changes on top.
fn view_with(
    store: &Store,
    header: &BlockHeader,
    changes: &[AccountUpdate],
) -> Result<View, QuoteError> {
    store
        .state_view(header.state_root)?
        .map(|state| View::new(state, changes))
        .ok_or(QuoteError::StateUnavailable(header.number))
}

/// Gives the pools with moving fees the ones of the next block. A pool that does not tell its
/// fee cannot be quoted, and is dropped.
fn set_fees(
    next: &mut NextBlock,
    pools: &mut Vec<Pool>,
    more: Option<More>,
) -> Result<(), QuoteError> {
    let moving = |pool: &Pool| {
        matches!(
            pool.kind,
            Kind::V3 {
                exchange: Exchange::Slipstream,
                ..
            }
        )
    };
    let asked = pools.iter().filter(|pool| moving(pool));
    let asked: Vec<_> = asked.map(|pool| pool.address).collect();
    let fees = match more {
        Some(more) => each(asked, more, |next, pool| Ok(next.fee(pool)))?,
        None => asked.into_iter().map(|pool| next.fee(pool)).collect(),
    };
    let mut fees = fees.into_iter();
    pools.retain_mut(|pool| {
        if !moving(pool) {
            return true;
        }
        let (Some(now), Kind::V3 { fee, .. }, State::V3(v3)) =
            (fees.next().flatten(), &mut pool.kind, &mut pool.state)
        else {
            warn!(pool = ?pool.address, "Pool left out: it does not tell its fee");
            return false;
        };
        if v3.fees() != [now; 2] {
            let Some(changed) = v3.with_fees([now; 2]) else {
                warn!(pool = ?pool.address, fee = now, "Pool left out: fee out of range");
                return false;
            };
            (*fee, *v3) = (now, changed);
        }
        true
    });
    Ok(())
}

/// Ring's wrapped form of a token, or zero.
fn wrapper(view: &View, token: Address) -> Result<Address, QuoteError> {
    let slot = load::mapping(token.into(), load::index(WRAPPERS_SLOT));
    let word = load::read(view, WRAPPERS, slot)?;
    Ok(H256(word.to_big_endian()).into())
}

/// Ring's pools count wrapped tokens, but pay with what the wrappers have at hand. Two pools can
/// share a wrapper: a route through both can ask for more than there is, and fails its test run.
fn set_limits(next: &mut NextBlock, view: &View, pools: &mut [Pool]) -> Result<(), QuoteError> {
    for pool in pools {
        let Some(most) = limits(next, view, pool)? else {
            continue;
        };
        if let State::V2(v2) = &mut pool.state {
            v2.most = most;
        }
    }
    Ok(())
}

/// What the wrappers of a pool of Ring's have of each token. `None` for other pools.
fn limits(next: &mut NextBlock, view: &View, pool: &Pool) -> Result<Option<[u128; 2]>, QuoteError> {
    let ring = Exchange::Ring;
    if !matches!(pool.kind, Kind::V2 { exchange } if exchange == ring) {
        return Ok(None);
    }
    let mut most = [0; 2];
    for (i, token) in [pool.token0, pool.token1].into_iter().enumerate() {
        let slot = load::index(PAIR_TOKENS + i as u64);
        let holder = Address::from(H256(load::read(view, pool.address, slot)?.to_big_endian()));
        most[i] = next.balance(token, holder).unwrap_or(0);
    }
    Ok(Some(most))
}

fn load_all(
    store: &Store,
    core: &[Address],
    head: &BlockHeader,
    known: &mut Known,
) -> Result<Snapshot, QuoteError> {
    let view = view_at(store, head)?;
    let mut next = NextBlock::after(store, head)?;
    let more = || NextBlock::after(store, head);
    let pairs = known.pairs.list().to_vec();
    let mut pools = uniswap(&view, &mut next, &pairs, known)?;
    for source in &mut known.curve.sources {
        let stable = usable(source.load(&view, next_header(head).timestamp))?.flatten();
        if let Some(pool) = stable {
            pools.extend(source.pools(&pairs, &Arc::new(pool)));
        }
    }
    pools.extend(known.fluid.load(&mut next, &view, Some(&more))?);
    pools.extend(known.probed.settled(&view, false, Some(head.hash()))?);
    Ok(Snapshot::new(head.number, head.hash(), pools, core))
}

/// The pools of Uniswap and its relatives between some pairs, those of V4 too as far as known.
fn uniswap(
    view: &View,
    next: &mut NextBlock,
    pairs: &[(Address, Address)],
    known: &mut Known,
) -> Result<Vec<Pool>, QuoteError> {
    let mut pools = Vec::new();
    for (token0, token1) in pairs.iter().copied() {
        for factory in &V2_FACTORIES {
            let exchange = factory.exchange;
            // The token inside, and the one the pool holds.
            let mut tokens = [(token0, token0), (token1, token1)];
            if exchange == Exchange::Ring {
                for (token, held) in &mut tokens {
                    *held = wrapper(view, *token)?;
                }
                tokens.sort_by_key(|(_, held)| *held);
            }
            let [(token0, held0), (token1, held1)] = tokens;
            if let Some(address) = factory.pool(view, [held0, held1], None)? {
                pools.push(Pool {
                    address,
                    token0,
                    token1,
                    kind: Kind::V2 { exchange },
                    state: State::V2(load::v2(view, address, exchange)?),
                });
            }
        }
        let mut add = |address, kind, state| {
            pools.push(Pool {
                address,
                token0,
                token1,
                kind,
                state,
            });
        };
        for factory in &V3_FACTORIES {
            for (tier, kind) in factory.tiers() {
                let Some(address) = factory.pool(view, [token0, token1], Some(tier))? else {
                    continue;
                };
                let place = load::Place::new(address, kind);
                // A pool can exist without a price.
                if !load::price(view, &place)?.sqrt_price.is_zero()
                    && let Some(v3) = usable(load::v3(view, &place))?
                {
                    add(address, kind, State::V3(v3));
                }
            }
        }
    }
    set_fees(next, &mut pools, None)?;
    set_limits(next, view, &mut pools)?;
    let usual = pairs.iter().flat_map(v4::Key::usual);
    let mut keys: BTreeMap<H256, v4::Key> = usual.map(|key| (key.id(), key)).collect();
    let (wanted, going) = (Pairs::new(pairs), Going::of(&pools));
    let seen = known.v4.keys.iter().filter(|(_, key)| key.wanted(&wanted));
    keys.extend(seen.map(|(id, key)| (*id, *key)));
    // Anybody can make pools, so only the best of each pair come.
    let mut all: BTreeMap<_, Vec<v4::Key>> = BTreeMap::new();
    for key in keys.into_values() {
        if key.plain() {
            all.entry(key.tokens()).or_default().push(key);
        } else {
            let (address, tokens, kind) = key.describe();
            known.probed.add(address, tokens, kind);
        }
    }
    let settled = settle(
        all,
        v4::MOST_OF_A_PAIR,
        |_| Vec::new(),
        |key| key.rank(view, &going),
        |key| Ok(usable(key.load(view))?.flatten()),
    )?;
    for (key, pool) in settled.taken {
        known.v4.keys.keep(key.id(), key, key.tokens());
        pools.push(pool);
    }
    for key in settled.left {
        known.v4.keys.let_go(&key.id(), key.tokens(), true);
    }
    let usual = pairs.iter().flat_map(ekubo::Key::usual);
    let mut keys: BTreeMap<H256, ekubo::Key> = usual.map(|key| (key.name(), key)).collect();
    let seen = known.ekubo.keys.iter();
    let seen = seen.filter(|(_, key)| key.wanted(&wanted));
    keys.extend(seen.map(|(name, key)| (*name, *key)));
    let mut all: BTreeMap<_, Vec<ekubo::Key>> = BTreeMap::new();
    for key in keys.into_values() {
        all.entry(key.tokens()).or_default().push(key);
    }
    let settled = settle(
        all,
        ekubo::MOST_OF_A_PAIR,
        |_| Vec::new(),
        |key| key.rank(view, &going),
        |key| Ok(usable(key.load(view))?.flatten()),
    )?;
    for (key, pool) in settled.taken {
        known.ekubo.keys.keep(key.name(), key, key.tokens());
        pools.push(pool);
    }
    for key in settled.left {
        known.ekubo.keys.let_go(&key.name(), key.tokens(), true);
    }
    Ok(pools)
}
