//! Writes down pools and the swaps that the chain did in them, for others to quote.
//!
//! One JSON object per line. `pool` lines have the state of a pool at the end of a block, and
//! what it quotes. `swap` lines have a real swap that was the first thing to happen to a pool in
//! the block after, so the state before it is known.

use ethrex_common::{Address, H256, U256, types::Log, utils::keccak};
use ethrex_quote_engine::{Kind, Pool, Snapshot, State};
use serde_json::{Value, json};
use std::{collections::HashMap, io::Write};

const BALANCER: Address = ethrex_common::H160([
    0xba, 0x12, 0x22, 0x22, 0x22, 0x22, 0x8d, 0x8b, 0xa4, 0x45, 0x95, 0x8a, 0x75, 0xa0, 0x70, 0x4d,
    0x56, 0x6b, 0xf2, 0xc8,
]);

/// Inputs to quote, as parts of about what a pool can take.
const PARTS: [u128; 3] = [100_000, 1_000, 20];

/// What tells pools apart: V4's share an address, and Curve's are seen once per pair.
fn name(pool: &Pool) -> String {
    match pool.kind {
        Kind::V4 { id, .. } | Kind::Ekubo { id, .. } => format!("{id:#x}"),
        _ => format!("{:#x}", pool.address),
    }
}

fn state(pool: &Pool) -> Option<Value> {
    Some(match (&pool.state, pool.kind) {
        (State::V2(v2), _) => {
            let reserves = [v2.reserve0, v2.reserve1].map(|r| r.to_string());
            json!({ "reserves": reserves, "keep": v2.keep })
        }
        (State::V3(v3), Kind::V3 { spacing, .. } | Kind::V4 { spacing, .. }) => json!({
            "price": format!("{:#x}", v3.sqrt_price()),
            "tick": v3.tick(),
            "liquidity": v3.liquidity()?.to_string(),
            "fees": v3.fees(),
            "spacing": spacing,
            "ticks": &**v3.ticks(),
        }),
        (
            State::Ekubo(ekubo),
            Kind::Ekubo {
                spacing, extension, ..
            },
        ) => json!({
            "extension": extension,
            "ekuboPrice": format!("{:#x}", ekubo.sqrt_price()),
            "tick": ekubo.tick(),
            "liquidity": ekubo.liquidity()?.to_string(),
            "fee": ekubo.fees()[0].to_string(),
            "spacing": spacing,
            "ticks": &**ekubo.ticks(),
        }),
        (State::Stable(stable), Kind::Curve { tokens }) => {
            json!({ "tokens": tokens, "stable": stable.state() })
        }
        (State::Fluid(fluid), _) => json!({ "fluid": fluid.state() }),
        (State::Sampled(sampled), _) => json!({ "sampled": sampled.samples() }),
        _ => return None,
    })
}

/// About the largest input.
fn size(pool: &Pool, zero_for_one: bool) -> u128 {
    let side = usize::from(!zero_for_one);
    match (&pool.state, pool.kind) {
        (State::V2(v2), _) => [v2.reserve0, v2.reserve1][side],
        (State::V3(v3), _) => v3.max_in(zero_for_one),
        (State::Fluid(fluid), _) => fluid.max_in(zero_for_one),
        (State::Sampled(sampled), _) => sampled.max_in(zero_for_one),
        // Pools over all prices have no end that means anything.
        (State::Ekubo(ekubo), _) => ekubo.max_in(zero_for_one).min(10u128.pow(24)),
        (State::Stable(stable), Kind::Curve { tokens }) => {
            let balances = &stable.state().balances;
            balances.get(tokens[side]).copied().unwrap_or(0)
        }
        _ => 0,
    }
}

fn describe(pool: &Pool) -> Option<Value> {
    let mut quotes = Vec::new();
    for zero_for_one in [true, false] {
        for part in PARTS {
            let amount = size(pool, zero_for_one) / part;
            if let Some(out) = pool.quote(amount, zero_for_one).filter(|out| *out > 0) {
                quotes.push(json!([zero_for_one, amount.to_string(), out.to_string()]));
            }
        }
    }
    Some(json!({
        "pool": name(pool),
        "protocol": pool.protocol(),
        "tokens": [pool.token0, pool.token1],
        "state": state(pool)?,
        "quotes": quotes,
    }))
}

/// Every pool with a state of its own, and how many there are of each protocol.
pub fn pools(to: &mut impl Write, snapshot: &Snapshot) -> eyre::Result<()> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for pool in &snapshot.pools {
        *count.entry(pool.protocol()).or_default() += 1;
        if let Some(mut line) = describe(pool) {
            line["block"] = snapshot.number.into();
            writeln!(to, "{line}")?;
        }
    }
    let mut count: Vec<_> = count.into_iter().collect();
    count.sort_unstable();
    println!("NOTE,pools {count:?}");
    Ok(())
}

/// A swap as its pool logs it: which of the two tokens it sold, and the amounts.
struct Swapped {
    zero_for_one: bool,
    amount_in: U256,
    amount_out: U256,
}

struct Topics {
    sync: H256,
    v2: H256,
    v3: H256,
    pancake: H256,
    v4: H256,
    curve: H256,
    unequal: [H256; 2],
    balancer: H256,
    fluid: H256,
}

/// Splits a signed amount into its sign and its size.
fn sized(word: U256) -> (bool, U256) {
    let negative = word.bit(255);
    let size = if negative { !word + 1 } else { word };
    (negative, size)
}

impl Topics {
    fn new() -> Self {
        let topic = |text: &str| keccak(text.as_bytes());
        Self {
            sync: topic("Sync(uint112,uint112)"),
            v2: topic("Swap(address,uint256,uint256,uint256,uint256,address)"),
            v3: topic("Swap(address,address,int256,int256,uint160,uint128,int24)"),
            pancake: topic(
                "Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)",
            ),
            v4: topic("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)"),
            curve: topic("TokenExchange(address,int128,uint256,int128,uint256)"),
            unequal: [
                topic("TokenExchange(address,uint256,uint256,uint256,uint256)"),
                topic("TokenExchange(address,uint256,uint256,uint256,uint256,uint256,uint256)"),
            ],
            balancer: topic("Swap(bytes32,address,address,uint256,uint256)"),
            fluid: topic("Swap(bool,uint256,uint256,address)"),
        }
    }

    fn swap(&self, pool: &Pool, log: &Log) -> Option<Swapped> {
        if log.topics.is_empty() && matches!(pool.kind, Kind::Ekubo { .. }) {
            // Amounts of 128 bits, by what the pool gets.
            let amount = |at: usize| {
                let bytes = log.data.get(at..at + 16)?.try_into().ok()?;
                Some(i128::from_be_bytes(bytes))
            };
            let (zero, one) = (amount(52)?, amount(68)?);
            let (sold, bought) = if zero > 0 { (zero, one) } else { (one, zero) };
            return (sold > 0 && bought < 0).then(|| Swapped {
                zero_for_one: zero > 0,
                amount_in: U256::from(sold.unsigned_abs()),
                amount_out: U256::from(bought.unsigned_abs()),
            });
        }
        let topic = *log.topics.first()?;
        let word = |i: usize| Some(U256::from_big_endian(log.data.get(32 * i..32 * (i + 1))?));
        if topic == self.v2 {
            let [in0, in1, out0, out1] = [word(0)?, word(1)?, word(2)?, word(3)?];
            // Some pay in both tokens, or borrow.
            return match (in0.is_zero(), in1.is_zero()) {
                (false, true) if out0.is_zero() => Some((true, in0, out1)),
                (true, false) if out1.is_zero() => Some((false, in1, out0)),
                _ => None,
            }
            .map(|(zero_for_one, amount_in, amount_out)| Swapped {
                zero_for_one,
                amount_in,
                amount_out,
            });
        }
        if topic == self.v3 || topic == self.pancake || topic == self.v4 {
            let ((minus0, size0), (minus1, size1)) = (sized(word(0)?), sized(word(1)?));
            if minus0 == minus1 {
                return None;
            }
            // V3 counts what the pool gets, V4 what the trader does.
            let zero_for_one = minus0 == (topic == self.v4);
            let (amount_in, amount_out) = if zero_for_one {
                (size0, size1)
            } else {
                (size1, size0)
            };
            return Some(Swapped {
                zero_for_one,
                amount_in,
                amount_out,
            });
        }
        if topic == self.balancer && pool.kind == Kind::Balancer {
            let [sold, bought] = [2, 3].map(|i| log.topics.get(i).map(|t| Address::from(*t)));
            let zero_for_one = match (sold?, bought?) {
                pair if pair == (pool.token0, pool.token1) => true,
                pair if pair == (pool.token1, pool.token0) => false,
                _ => return None,
            };
            return Some(Swapped {
                zero_for_one,
                amount_in: word(0)?,
                amount_out: word(1)?,
            });
        }
        if topic == self.curve || self.unequal.contains(&topic) {
            let (Kind::Curve { tokens } | Kind::CurveTried { tokens, .. }) = pool.kind else {
                return None;
            };
            let [sold, bought] = [word(0)?, word(2)?].map(|i| usize::try_from(i).ok());
            let zero_for_one = match [sold?, bought?] {
                pair if pair == tokens => true,
                [a, b] if [b, a] == tokens => false,
                _ => return None,
            };
            return Some(Swapped {
                zero_for_one,
                amount_in: word(1)?,
                amount_out: word(3)?,
            });
        }
        if topic == self.fluid {
            return Some(Swapped {
                zero_for_one: !word(0)?.is_zero(),
                amount_in: word(1)?,
                amount_out: word(2)?,
            });
        }
        None
    }
}

/// The swaps of a block that came first in their pools. `before` is the state it started from.
pub fn swaps(to: &mut impl Write, before: &Snapshot, logs: &[&Log]) -> eyre::Result<()> {
    let topics = Topics::new();
    // By address, and for V4 by pool.
    let mut first: HashMap<(Address, Option<H256>), Vec<&Log>> = HashMap::new();
    for log in logs {
        let id = match log.topics.get(1) {
            // Ekubo's have the pool in their data.
            None if log.data.len() == 116 => log.data.get(20..52).map(H256::from_slice),
            id => id.copied(),
        };
        // Balancer's vault names the pool by an id that starts with its address.
        let pool = id.filter(|_| log.address == BALANCER);
        let pool = pool.map(|id| Address::from_slice(&id.0[..20]));
        let keys = [
            Some((pool.unwrap_or(log.address), None)),
            id.map(|id| (log.address, Some(id))),
        ];
        for key in keys.into_iter().flatten() {
            let seen = first.entry(key).or_default();
            if seen.len() < 2 {
                seen.push(log);
            }
        }
    }
    for pool in &before.pools {
        let id = match pool.kind {
            Kind::V4 { id, .. } | Kind::Ekubo { id, .. } => Some(id),
            _ => None,
        };
        let Some(seen) = first.get(&(pool.address, id)) else {
            continue;
        };
        // V2 tells its new reserves before the swap that made them.
        let log = match seen[..] {
            [sync, swap] if sync.topics.first() == Some(&topics.sync) => swap,
            [swap, ..] => swap,
            [] => continue,
        };
        let Some(swap) = topics.swap(pool, log) else {
            continue;
        };
        let Some(state) = state(pool) else { continue };
        let ours = u128::try_from(swap.amount_in)
            .ok()
            .and_then(|amount| pool.quote(amount, swap.zero_for_one));
        let line = json!({
            "swap": [swap.zero_for_one, swap.amount_in.to_string(), swap.amount_out.to_string()],
            "ours": ours.map(|out| out.to_string()),
            "block": before.number + 1,
            "pool": name(pool),
            "protocol": pool.protocol(),
            "tokens": [pool.token0, pool.token1],
            "state": state,
        });
        writeln!(to, "{line}")?;
    }
    Ok(())
}

/// Counts events by contract and sort, to see which exchanges people use.
#[derive(Default)]
pub struct Events(HashMap<(Address, H256), usize>);

impl Events {
    pub fn add(&mut self, logs: &[&Log]) {
        for log in logs {
            let topic = log.topics.first().copied().unwrap_or_default();
            *self.0.entry((log.address, topic)).or_default() += 1;
        }
    }

    /// The most frequent first.
    pub fn write(self, to: &mut impl Write) -> eyre::Result<()> {
        let mut events: Vec<_> = self.0.into_iter().collect();
        events.sort_unstable_by_key(|(event, count)| (std::cmp::Reverse(*count), *event));
        for ((address, topic), count) in events {
            writeln!(to, "{count},{address:#x},{topic:#x}")?;
        }
        Ok(())
    }
}
