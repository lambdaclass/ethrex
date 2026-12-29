//! Pools as a stream of messages: what the node's `quotePools` subscription sends, and a
//! [`Book`] that keeps the pools those messages tell of, to quote and route on another machine.
//!
//! The first messages of a subscription bring every pool with all of its state. Later ones bring
//! what changed since the last message that was sent. That holds after a reorg too, and when the
//! client was too slow for some blocks: there is nothing to undo, and nothing to ask again.

use crate::{
    AnyPool, Edge, EkuboPool, FluidPool, Route, SampledPool, StablePool, V2Pool, V3Pool,
    ekubo::EkuboState, fluid::FluidState, route_that_fits, sampled::Samples, stable::StableState,
    v3::Fees, v3::Ticks, v3::V3State, wire,
};
use ruint::aliases::U256;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::Arc,
};

/// Wrapped ETH on mainnet. ETH itself is address zero, and counts as it in routes.
pub const WETH: [u8; 20] = [
    0xc0, 0x2a, 0xaa, 0x39, 0xb2, 0x23, 0xfe, 0x8d, 0x0a, 0x0e, 0x5c, 0x4f, 0x27, 0xea, 0xd9, 0x08,
    0x3c, 0x75, 0x6c, 0xc2,
];

/// One message. A client that applies it has the pools as they are at the block it names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    #[serde(with = "wire")]
    pub block_number: u64,
    #[serde(with = "wire")]
    pub block_hash: [u8; 32],
    /// Whether this is all there is to tell about the block. Pools that the node knows by trying
    /// swaps in them can be missing until then. Every block that the client is told of ends with
    /// such a message, even if nothing changed.
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<Added>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<Changed>,
    /// Pools that cannot be used now, or are no longer followed. One that comes back is in
    /// `added` again, under the same number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Added {
    /// The pool's number in this subscription.
    pub pool: u32,
    #[serde(flatten)]
    pub about: About,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    pub pool: u32,
    pub state: State,
}

/// What stays the same about a pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct About {
    pub protocol: String,
    /// For Uniswap V4 this is the pool manager.
    #[serde(with = "wire")]
    pub address: [u8; 20],
    #[serde(with = "wire")]
    pub token0: [u8; 20],
    #[serde(with = "wire")]
    pub token1: [u8; 20],
    /// What the smallest swap takes in gas. Sampled pools tell theirs with their state.
    pub gas: u32,
    /// Which tokens of a Curve pool token0 and token1 are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_indexes: Option<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v4: Option<V4Key>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ekubo: Option<EkuboKey>,
}

/// What it takes to call an Ekubo pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EkuboKey {
    #[serde(with = "wire")]
    pub id: [u8; 32],
    /// In parts of 2^64.
    #[serde(with = "wire")]
    pub fee: u64,
    /// Zero for liquidity over all prices.
    pub tick_spacing: i32,
    #[serde(with = "wire")]
    pub extension: [u8; 20],
}

/// What it takes to call a Uniswap V4 pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V4Key {
    #[serde(with = "wire")]
    pub id: [u8; 32],
    /// The pool's own fee, without the protocol's.
    pub fee: u32,
    pub tick_spacing: i32,
    #[serde(with = "wire")]
    pub hooks: [u8; 20],
}

/// Everything that a quote depends on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    V2(V2),
    /// Uniswap V3, V4 without hooks, and those like them.
    V3(V3),
    Ekubo(Ekubo),
    /// Curve pools of tokens of about equal value.
    Curve(StableState),
    Fluid(Box<FluidState>),
    /// What the pool gave for some inputs.
    Sampled(Samples),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct V2 {
    #[serde(with = "wire")]
    pub reserves: [u128; 2],
    /// Share of the input left after the fee, in 1e-4.
    pub keep: u32,
    /// The most the pool can pay of each token, if that can be less than its reserves.
    #[serde(default, with = "wire", skip_serializing_if = "Option::is_none")]
    pub most: Option<[u128; 2]>,
}

impl From<&V2Pool> for V2 {
    fn from(pool: &V2Pool) -> Self {
        Self {
            reserves: [pool.reserve0, pool.reserve1],
            keep: pool.keep,
            most: Some(pool.most).filter(|most| *most != [u128::MAX; 2]),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V3 {
    #[serde(with = "wire")]
    pub sqrt_price: U256,
    pub tick: i32,
    #[serde(with = "wire")]
    pub liquidity: u128,
    /// In millionths, for selling token0 and token1.
    pub fees: Fees,
    /// Left out when they are the same as before: most swaps move only the price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<Arc<Ticks>>,
}

impl From<&V3Pool> for V3 {
    /// With its ticks.
    fn from(pool: &V3Pool) -> Self {
        Self {
            sqrt_price: pool.sqrt_price(),
            tick: pool.tick(),
            liquidity: pool.liquidity().unwrap_or_default(),
            fees: pool.fees(),
            ticks: Some(Arc::clone(pool.ticks())),
        }
    }
}

/// As [`V3`], with prices of 128 binary digits and a fee in parts of 2^64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ekubo {
    #[serde(with = "wire")]
    pub sqrt_price: U256,
    pub tick: i32,
    #[serde(with = "wire")]
    pub liquidity: u128,
    #[serde(with = "wire")]
    pub fee: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<Arc<Ticks>>,
}

impl From<&EkuboPool> for Ekubo {
    /// With its ticks.
    fn from(pool: &EkuboPool) -> Self {
        Self {
            sqrt_price: pool.sqrt_price(),
            tick: pool.tick(),
            liquidity: pool.liquidity().unwrap_or_default(),
            fee: pool.fees()[0],
            ticks: Some(Arc::clone(pool.ticks())),
        }
    }
}

/// A message that does not fit what came before it. Subscribe again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadUpdate {
    /// The number of the pool that it is about.
    pub pool: u32,
}

impl fmt::Display for BadUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the message does not fit what is known of pool {}",
            self.pool
        )
    }
}

impl std::error::Error for BadUpdate {}

/// A pool in a [`Book`].
#[derive(Clone, Debug)]
pub struct Pool {
    pub about: About,
    curve: Curve,
}

#[derive(Clone, Debug)]
enum Curve {
    V2(V2Pool),
    V3(V3Pool),
    Ekubo(EkuboPool),
    /// Shared by the pairs of a pool, so that a route swaps in it only once.
    Stable(Arc<StablePool>, [usize; 2]),
    Fluid(Box<FluidPool>),
    Sampled(SampledPool),
}

impl Pool {
    /// As the route search takes it.
    pub fn any(&self) -> AnyPool<'_> {
        match &self.curve {
            Curve::V2(pool) => AnyPool::V2(pool),
            Curve::V3(pool) => AnyPool::V3(pool),
            Curve::Ekubo(pool) => AnyPool::Ekubo(pool),
            Curve::Fluid(pool) => AnyPool::Fluid(pool),
            Curve::Sampled(pool) => AnyPool::Sampled(pool),
            Curve::Stable(pool, [token0, token1]) => AnyPool::Stable {
                pool,
                token0: *token0,
                token1: *token1,
            },
        }
    }

    /// What the pool gives for an input: the same as the node says.
    pub fn quote(&self, amount_in: u128, zero_for_one: bool) -> Option<u128> {
        self.any().quote(amount_in, zero_for_one)
    }
}

/// The pools of one subscription.
#[derive(Clone, Debug, Default)]
pub struct Book {
    block: Option<(u64, [u8; 32])>,
    complete: bool,
    pools: BTreeMap<u32, Pool>,
}

impl Book {
    /// Number and hash of the block that the pools are at. `None` before the first message.
    pub fn block(&self) -> Option<(u64, [u8; 32])> {
        self.block
    }

    /// Whether all that there is to know about the block has come.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The pools by their number.
    pub fn pools(&self) -> &BTreeMap<u32, Pool> {
        &self.pools
    }

    /// Takes in the next message. After an error the book is of no more use.
    pub fn apply(&mut self, update: Update) -> Result<(), BadUpdate> {
        for pool in update.removed {
            self.pools.remove(&pool).ok_or(BadUpdate { pool })?;
        }
        for Added { pool, about, state } in update.added {
            let curve = self.curve(&about, None, state);
            let curve = curve.ok_or(BadUpdate { pool })?;
            self.pools.insert(pool, Pool { about, curve });
        }
        for Changed { pool, state } in update.changed {
            let old = self.pools.get(&pool).ok_or(BadUpdate { pool })?;
            let curve = self.curve(&old.about, Some(&old.curve), state);
            let curve = curve.ok_or(BadUpdate { pool })?;
            if let Some(old) = self.pools.get_mut(&pool) {
                old.curve = curve;
            }
        }
        self.block = Some((update.block_number, update.block_hash));
        self.complete = update.complete;
        Ok(())
    }

    fn curve(&self, about: &About, old: Option<&Curve>, state: State) -> Option<Curve> {
        Some(match state {
            State::V2(state) => Curve::V2(V2Pool {
                reserve0: state.reserves[0],
                reserve1: state.reserves[1],
                keep: state.keep,
                most: state.most.unwrap_or([u128::MAX; 2]),
            }),
            State::Fluid(state) => Curve::Fluid(Box::new(FluidPool::new(*state)?)),
            State::Sampled(samples) => Curve::Sampled(SampledPool::from_samples(samples)?),
            State::Curve(state) => {
                let tokens = about.token_indexes?;
                if tokens.iter().any(|token| *token >= state.balances.len()) {
                    return None;
                }
                let same = self.pools.values().find_map(|pool| match &pool.curve {
                    Curve::Stable(stable, _) if *stable.state() == state => {
                        (pool.about.address == about.address).then(|| Arc::clone(stable))
                    }
                    _ => None,
                });
                let stable = match same {
                    Some(stable) => stable,
                    None => Arc::new(StablePool::new(state)?),
                };
                Curve::Stable(stable, tokens)
            }
            State::Ekubo(state) => {
                let ticks = match (state.ticks, old) {
                    (Some(ticks), _) => ticks,
                    (None, Some(Curve::Ekubo(old))) => {
                        let moved = old.moved_to(state.sqrt_price, state.tick, state.liquidity);
                        if let Some(moved) = moved {
                            return Some(Curve::Ekubo(moved));
                        }
                        Arc::clone(old.ticks())
                    }
                    (None, _) => return None,
                };
                Curve::Ekubo(EkuboPool::new(&EkuboState {
                    sqrt_price: state.sqrt_price,
                    tick: state.tick,
                    liquidity: state.liquidity,
                    fees: [state.fee; 2],
                    ticks,
                })?)
            }
            State::V3(V3 {
                sqrt_price,
                tick,
                liquidity,
                fees,
                ticks,
            }) => {
                let ticks = match (ticks, old) {
                    (Some(ticks), _) => ticks,
                    (None, Some(Curve::V3(old))) => {
                        let old_fees = old.fees() == fees;
                        let old = if old_fees {
                            Some(old.clone())
                        } else {
                            old.with_fees(fees)
                        };
                        let moved = old.as_ref();
                        let moved = moved.and_then(|old| old.moved_to(sqrt_price, tick, liquidity));
                        if let Some(moved) = moved {
                            return Some(Curve::V3(moved));
                        }
                        Arc::clone(old?.ticks())
                    }
                    (None, _) => return None,
                };
                Curve::V3(V3Pool::new(&V3State {
                    sqrt_price,
                    tick,
                    liquidity,
                    fees,
                    ticks,
                })?)
            }
        })
    }

    /// The best way to spend `amount_in` over all the pools, as the node searches it. Each leg
    /// names its pool by its number. `gas_price` is what a unit of gas costs in `token_out`.
    pub fn route(
        &self,
        token_in: [u8; 20],
        token_out: [u8; 20],
        amount_in: u128,
        gas_price: f64,
    ) -> Option<Route> {
        let mut tokens = HashMap::new();
        let mut number = |token: [u8; 20]| {
            let next = tokens.len();
            let token = if token == [0; 20] { WETH } else { token };
            *tokens.entry(token).or_insert(next)
        };
        let (token_in, token_out) = (number(token_in), number(token_out));
        if token_in == token_out {
            return None;
        }
        let edges: Vec<Edge> = self
            .pools
            .values()
            .map(|pool| Edge {
                pool: pool.any(),
                token0: number(pool.about.token0),
                token1: number(pool.about.token1),
                gas: pool.about.gas,
            })
            .collect();
        let numbers: Vec<u32> = self.pools.keys().copied().collect();
        let mut route = route_that_fits(&edges, token_in, token_out, amount_in, gas_price, &[])?;
        for leg in &mut route.legs {
            leg.pool = numbers[leg.pool] as usize;
        }
        Some(route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: [u8; 20] = [1; 20];
    const TWO: [u8; 20] = [2; 20];

    fn update(rest: &str) -> Update {
        let hash = format!("0x{}", "ab".repeat(32));
        let text =
            format!(r#"{{"blockNumber":"0x10","blockHash":"{hash}","complete":true,{rest}}}"#);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    fn about(token0: [u8; 20], token1: [u8; 20]) -> String {
        let [address, token0, token1] = [[9; 20], token0, token1].map(|a| wire::Wire::write(&a));
        format!(
            r#""protocol":"x","address":"{address}","token0":"{token0}","token1":"{token1}","gas":60000"#
        )
    }

    /// The format is a promise to other people's clients.
    #[test]
    fn reads_what_is_documented() {
        let mut book = Book::default();
        let (about, none) = (about(ONE, [0; 20]), "\"pool\":7");
        let added = format!(
            r#""added":[{{{none},{about},"state":{{"v2":{{"reserves":["0x3b9aca00","0x3b9aca00"],"keep":9970}}}}}},
            {{"pool":8,{about},"state":{{"v3":{{"sqrtPrice":"0x1000000000000000000000000","tick":0,
            "liquidity":"0x3b9aca00","fees":[500,500],"ticks":{{"spacing":10,"lo":-2560,"hi":2550,
            "list":[[-100,"1000000000"],[100,"-1000000000"]]}}}}}}}}]"#
        );
        book.apply(update(&added)).unwrap();
        assert_eq!(book.block(), Some((16, [0xab; 32])));
        assert_eq!(
            book.pools()[&7].quote(1_000, true),
            V2Pool::new(10u128.pow(9), 10u128.pow(9)).quote(1_000, true)
        );
        assert_eq!(book.pools()[&8].quote(1_000, true), Some(998));
        // ETH counts as WETH. The larger part goes where the fee is lower.
        let route = book.route(ONE, WETH, 1_000_000, 0.0).unwrap();
        assert_eq!(
            route
                .legs
                .iter()
                .max_by_key(|leg| leg.amount_in)
                .unwrap()
                .pool,
            8
        );

        // Without its ticks, a pool keeps those it had.
        let moved = r#""changed":[{"pool":8,"state":{"v3":{"sqrtPrice":"0x1000000000000000000000000",
            "tick":0,"liquidity":"0x3b9aca00","fees":[3000,3000]}}}],"removed":[7]"#;
        book.apply(update(moved)).unwrap();
        assert_eq!(book.pools().len(), 1);
        assert!(book.pools()[&8].quote(1_000_000, true) < Some(997_100));
    }

    /// At the very price of a tick, only the tick number tells whether it was crossed.
    #[test]
    fn a_pool_that_stopped_on_a_tick_is_the_same_after_the_trip() {
        let start = V3Pool::new(&V3State {
            sqrt_price: U256::ONE << 96,
            tick: 0,
            liquidity: 10u128.pow(18),
            fees: [500; 2],
            ticks: Arc::new(Ticks {
                spacing: 10,
                lo: -5120,
                hi: 5110,
                list: vec![(-100, 6 * 10i128.pow(17)), (50, -5 * 10i128.pow(17))],
            }),
        })
        .unwrap();
        let mut tried = 0;
        for there in [true, false] {
            let mut stops = start.stop_costs(there);
            // Near the end of the loaded ticks the node loads the pool again.
            stops.truncate(2);
            for cost in stops {
                let (_, pool) = start.swap(cost, there).unwrap();
                let v3 = V3::from(&pool);
                let copy = V3Pool::new(&V3State {
                    sqrt_price: v3.sqrt_price,
                    tick: v3.tick,
                    liquidity: v3.liquidity,
                    fees: v3.fees,
                    ticks: v3.ticks.unwrap(),
                })
                .unwrap();
                let moved = start
                    .moved_to(v3.sqrt_price, v3.tick, v3.liquidity)
                    .unwrap();
                for amount in (0..60).map(|i| 1u128 << i) {
                    for back in [true, false] {
                        let real = pool.quote(amount, back);
                        assert_eq!(copy.quote(amount, back), real);
                        assert_eq!(moved.quote(amount, back), real);
                        tried += usize::from(real.is_some());
                    }
                }
            }
        }
        assert!(tried > 100, "{tried}");
    }

    /// A swap in a pool moves all of its pairs, so a route may use only one of them.
    #[test]
    fn pairs_of_one_pool_stay_one_pool() {
        let curve = |tokens: &str| {
            format!(
                r#""tokenIndexes":{tokens},"state":{{"curve":{{"balances":["0x3b9aca00","0x3b9aca00","0x3b9aca00"],
                "rates":["0xde0b6b3a7640000","0xde0b6b3a7640000","0xde0b6b3a7640000"],"amp":20000,
                "fee":4000000,"offpeg":0,"adminFee":0,"legacy":false}}}}"#
            )
        };
        let points = r#"["0xa","0x9"],["0x3e8","0x3e7"]"#;
        let owner = wire::Wire::write(&[9u8; 20]);
        let sampled = format!(
            r#""state":{{"sampled":{{"points":[[{points}],[{points}]],"gas":[[],[["0xa",5]]],"owner":"{owner}"}}}}"#
        );
        let (first, second) = (about(ONE, TWO), about(TWO, WETH));
        for state in [[curve("[0,1]"), curve("[1,2]")], [sampled.clone(), sampled]] {
            let mut book = Book::default();
            let added = format!(
                r#""added":[{{"pool":0,{first},{}}},{{"pool":1,{second},{}}}]"#,
                state[0], state[1]
            );
            book.apply(update(&added)).unwrap();
            assert!(book.route(ONE, TWO, 500, 0.0).is_some());
            assert!(book.route(TWO, WETH, 500, 0.0).is_some());
            assert_eq!(book.route(ONE, WETH, 500, 0.0), None);
        }
    }

    #[test]
    fn keeps_to_what_a_pool_can_pay() {
        let v2 = V2Pool {
            most: [50, u128::MAX],
            ..V2Pool::new(1_000_000, 1_000_000)
        };
        let text = serde_json::to_string(&State::V2((&v2).into())).unwrap();
        let mut book = Book::default();
        let about = about(ONE, TWO);
        let added = format!(r#""added":[{{"pool":0,{about},"state":{text}}}]"#);
        book.apply(update(&added)).unwrap();
        assert_eq!(book.pools()[&0].quote(100, false), None);
        assert_eq!(book.pools()[&0].quote(100, true), v2.quote(100, true));
    }

    #[test]
    fn says_so_when_a_message_does_not_fit() {
        let v2 = r#""state":{"v2":{"reserves":["0x1","0x1"],"keep":9970}}"#;
        let v3 = r#""state":{"v3":{"sqrtPrice":"0x1","tick":0,"liquidity":"0x1","fees":[1,1]}}"#;
        let curve = r#""state":{"curve":{"balances":["0x1","0x1"],"rates":["0x1","0x1"],"amp":1,
            "fee":0,"offpeg":0,"adminFee":0,"legacy":false}},"tokenIndexes":[0,2]"#;
        let about = about(ONE, TWO);
        for bad in [
            r#""removed":[3]"#.to_owned(),
            format!(r#""changed":[{{"pool":3,{v2}}}]"#),
            format!(r#""added":[{{"pool":3,{about},{v3}}}]"#),
            format!(r#""added":[{{"pool":3,{about},{curve}}}]"#),
        ] {
            assert_eq!(
                Book::default().apply(update(&bad)),
                Err(BadUpdate { pool: 3 }),
                "{bad}"
            );
        }
    }
}
