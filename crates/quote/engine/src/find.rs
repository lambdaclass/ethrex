//! Finds pools that are followed by trying swaps in them, by asking the registries on chain:
//! Curve's for the pools that [`crate::curve`] leaves out, and Maverick's. Balancer V2 has none
//! that tells pools by token. Some of its pools are named here, and the others show when they trade.

use crate::{Kind, WETH, ask::NextBlock, hex};
use bytes::Bytes;
use ethrex_common::{Address, H160, H256, U256, types::Log};
use std::collections::BTreeSet;

/// Curve's registry of its registries.
const CURVE: Address = H160(hex(b"f98b45fa17de75fb1ad0e7afd971b0ca00e379fc"));
const MAVERICK: Address = H160(hex(b"0a7e848aca42d879ef06507fca0e7b33a0a63c1e"));
pub(crate) const BALANCER: Address = H160(hex(b"ba12222222228d8ba445958a75a0704d566bf2c8"));

/// `find_pools_for_coins(address,address)`, `coins(uint256)`, and `gamma()`, which only pools
/// for tokens of unequal value have.
const FIND: [u8; 4] = hex(b"a064072b");
const COINS: [u8; 4] = hex(b"c6610657");
const GAMMA: [u8; 4] = hex(b"b1373929");
/// `lookup(address,address,uint256,uint256)`.
const LOOKUP: [u8; 4] = hex(b"e262790d");
/// `keccak("Swap(bytes32,address,address,uint256,uint256)")`: the vault names the pool and the two
/// tokens.
const BALANCER_SWAP: H256 = H256(hex(
    b"2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b",
));
/// Pairs of tokens that Balancer's pools were seen to trade, at most.
const MAX_SEEN: usize = 10_000;
/// `getPoolTokens(bytes32)`.
const POOL_TOKENS: [u8; 4] = hex(b"f94d4668");

/// Balancer pools that traded in December 2026, or hold much. A pool's address starts its name.
const BALANCER_POOLS: [[u8; 32]; 10] = [
    hex(b"06df3b2bbb68adc8b0e302443692037ed9f91b42000000000000000000000063"),
    hex(b"a6f548df93de924d73be7d25dc02554c6bd66db500020000000000000000000e"),
    hex(b"5c6ee304399dbdb9c8ef030ab642b10820db8f56000200000000000000000014"),
    hex(b"0b09dea16768f0799065c475be02919503cb2a3500020000000000000000001a"),
    hex(b"96646936b91d6b9d7d0c47c496afbf3d6ec7b6f8000200000000000000000019"),
    hex(b"8353157092ed8be69a9df8f95af097bbf33cb2af0000000000000000000005d9"),
    hex(b"2e01c96ccfde303079b506eed2c8850a034845c20002000000000000000007c1"),
    hex(b"4f883b5c0c01fe13cedd05c684f00266b0626e230002000000000000000006ad"),
    hex(b"3e5fa9518ea95c3e533eb377c001702a9aacaa32000200000000000000000052"),
    hex(b"de8c195aa41c11a0c4787372defbbddaa31306d2000200000000000000000181"),
];

/// Pools taken from one registry for a pair, the largest first.
const MOST: usize = 6;
/// A pool this many times smaller than the largest of its pair is not worth following.
const TOO_SMALL: f64 = 1_000.0;
const MAX_COINS: usize = 8;
/// Pools whose balances a token may not tell before no more are asked about.
const MOST_SILENT: usize = 8;
/// Maverick pools listed per pair.
const MAX_LISTED: u64 = 100;

type Found = (Address, [Address; 2], Kind);

/// Balancer's pools that traded, each with two of its tokens.
#[derive(Clone, Debug, Default)]
pub(crate) struct Traded(BTreeSet<(Address, Address, Address)>);

impl Traded {
    /// Takes note of a swap in Balancer's vault. Gives the pool if it was not known to trade the
    /// two tokens.
    pub fn note(
        &mut self,
        log: &Log,
        any: bool,
        wanted: impl Fn(Address, Address) -> bool,
    ) -> Option<Found> {
        let [event, id, sold, bought] = log.topics[..] else {
            return None;
        };
        if log.address != BALANCER || event != BALANCER_SWAP {
            return None;
        }
        let pool = Address::from_slice(&id.0[..20]);
        let (sold, bought) = (Address::from(sold), Address::from(bought));
        let tokens = [sold.min(bought), sold.max(bought)];
        // Somebody may ask for its tokens later. Those of our pairs have room of their own.
        let room = match wanted(tokens[0], tokens[1]) {
            true => 2 * MAX_SEEN,
            false if any => MAX_SEEN,
            false => 0,
        };
        if self.0.len() >= room {
            return None;
        }
        let new = self.0.insert((tokens[0], tokens[1], pool));
        new.then_some((pool, tokens, Kind::Balancer))
    }

    pub fn between(&self, a: Address, b: Address) -> impl Iterator<Item = Found> {
        let (a, b) = (a.min(b), a.max(b));
        let all = (a, b, Address::zero())..=(a, b, Address::repeat_byte(0xff));
        let pools = self.0.range(all);
        pools.map(|(a, b, pool)| (*pool, [*a, *b], Kind::Balancer))
    }
}

/// The pools for a pair. `followed` tells those that need no trying.
pub(crate) fn pools(
    next: &mut NextBlock,
    pair: (Address, Address),
    followed: impl Fn(Address) -> bool,
) -> Vec<Found> {
    let mut found = curve(next, pair, followed);
    found.extend(maverick(next, pair));
    found.extend(balancer(next, pair));
    found
}

fn curve(
    next: &mut NextBlock,
    pair: (Address, Address),
    followed: impl Fn(Address) -> bool,
) -> Vec<Found> {
    let question = [&FIND[..], &word(pair.0), &word(pair.1)].concat();
    let mut listed = addresses(next.call(CURVE, question));
    // Two registries can know the same pool.
    listed.sort_unstable();
    listed.dedup();
    listed.retain(|pool| !followed(*pool));
    let mut found = Vec::new();
    for pool in largest(next, listed, pair) {
        let coins: Vec<Address> = (0..MAX_COINS)
            .map_while(|i| {
                let place = U256::from(i).to_big_endian();
                answer(next.call(pool, [&COINS[..], &place].concat()))
            })
            .map(address)
            .collect();
        let at = |token| coins.iter().position(|coin| *coin == token);
        // Pools of another pool's shares are listed for that pool's tokens too.
        if let (Some(i), Some(j)) = (at(pair.0), at(pair.1)) {
            let unequal = answer(next.call(pool, GAMMA.to_vec())).is_some();
            let kind = Kind::CurveTried {
                tokens: [i, j],
                unequal,
            };
            found.push((pool, [pair.0, pair.1], kind));
        }
    }
    found
}

fn maverick(next: &mut NextBlock, pair: (Address, Address)) -> Vec<Found> {
    let tokens = [pair.0.min(pair.1), pair.0.max(pair.1)];
    let question = [
        &LOOKUP[..],
        &word(tokens[0]),
        &word(tokens[1]),
        &[0; 32],
        &U256::from(MAX_LISTED).to_big_endian(),
    ];
    let listed = addresses(next.call(MAVERICK, question.concat()));
    let pools = largest(next, listed, pair).into_iter();
    pools.map(|pool| (pool, tokens, Kind::Maverick)).collect()
}

fn balancer(next: &mut NextBlock, pair: (Address, Address)) -> Vec<Found> {
    let mut found = Vec::new();
    for id in &BALANCER_POOLS {
        let tokens = addresses(next.call(BALANCER, [&POOL_TOKENS[..], &id[..]].concat()));
        if tokens.contains(&pair.0) && tokens.contains(&pair.1) {
            let pool = Address::from_slice(&id[..20]);
            found.push((pool, [pair.0, pair.1], Kind::Balancer));
        }
    }
    found
}

/// The pools that hold most of the pair's tokens.
fn largest(next: &mut NextBlock, pools: Vec<Address>, pair: (Address, Address)) -> Vec<Address> {
    let mut sizes: Vec<(f64, Address)> = Vec::new();
    let mut silent = 0;
    for pool in pools {
        let mut held = |token| {
            let tokens = next.balance(token, pool)? as f64;
            // Some pools wrap their ETH only when they pay it out.
            let ether = (token == WETH).then(|| next.ether(pool)).flatten();
            Some(tokens + ether.unwrap_or_default() as f64)
        };
        let (Some(one), Some(other)) = (held(pair.0), held(pair.1)) else {
            // Some balances are more than we count. But a token that tells none may take long not to.
            silent += 1;
            if silent == MOST_SILENT {
                break;
            }
            continue;
        };
        // As in a pool of the two alone. Tokens have different units, which this leaves in all.
        let size = (one * other).sqrt();
        if size > 0.0 {
            sizes.push((size, pool));
        }
    }
    sizes.sort_by(|a, b| b.0.total_cmp(&a.0));
    let floor = sizes.first().map_or(0.0, |first| first.0 / TOO_SMALL);
    sizes.retain(|(size, _)| *size >= floor);
    sizes.truncate(MOST);
    sizes.into_iter().map(|(_, pool)| pool).collect()
}

fn word(address: Address) -> [u8; 32] {
    U256::from_big_endian(address.as_bytes()).to_big_endian()
}

fn address(word: U256) -> Address {
    Address::from_slice(&word.to_big_endian()[12..])
}

type Answer = Option<Result<Bytes, Bytes>>;

fn answer(answer: Answer) -> Option<U256> {
    let answer = answer?.ok()?;
    (answer.len() == 32).then(|| U256::from_big_endian(&answer))
}

/// The list of addresses that the answer's first word points to. Empty if there is none.
fn addresses(answer: Answer) -> Vec<Address> {
    let Some(Ok(answer)) = answer else {
        return Vec::new();
    };
    let words: Vec<U256> = answer
        .as_chunks::<32>()
        .0
        .iter()
        .map(|word| U256::from_big_endian(word))
        .collect();
    let small = |word: &U256| usize::try_from(*word).unwrap_or(usize::MAX);
    let start = words.first().map_or(usize::MAX, small) / 32;
    let Some((length, list)) = words.get(start..).and_then(<[U256]>::split_first) else {
        return Vec::new();
    };
    list.iter()
        .take(small(length))
        .copied()
        .map(address)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_of_balancer_pools_by_their_swaps() {
        let token = Address::from_low_u64_be;
        let mut id = H256::repeat_byte(3);
        id.0[..20].copy_from_slice(&token(9).0);
        let swap = |address, sold: u64, bought: u64| Log {
            address,
            topics: vec![BALANCER_SWAP, id, token(sold).into(), token(bought).into()],
            data: Bytes::new(),
        };
        let note = |traded: &mut Traded, log: &Log| traded.note(log, false, |a, _| a == token(1));
        let mut traded = Traded::default();
        let pool = (token(9), [token(1), token(2)], Kind::Balancer);
        assert_eq!(note(&mut traded, &swap(token(5), 2, 1)), None);
        assert_eq!(note(&mut traded, &swap(BALANCER, 2, 1)), Some(pool));
        assert_eq!(note(&mut traded, &swap(BALANCER, 1, 2)), None);
        assert!(note(&mut traded, &swap(BALANCER, 1, 3)).is_some());
        // Others only where any token may be asked for.
        let other = swap(BALANCER, 4, 3);
        assert_eq!(note(&mut traded, &other), None);
        assert!(traded.note(&other, true, |_, _| false).is_some());
        let between = |a, b| traded.between(token(a), token(b)).collect::<Vec<_>>();
        assert_eq!(between(2, 1), [pool]);
        assert_eq!(between(2, 3), []);
    }

    #[test]
    fn reads_lists_and_refuses_odd_ones() {
        let words = |words: &[u64]| -> Answer {
            let words = words.iter().flat_map(|n| U256::from(*n).to_big_endian());
            Some(Ok(words.collect::<Vec<u8>>().into()))
        };
        let low = Address::from_low_u64_be;
        assert_eq!(addresses(words(&[32, 2, 7, 8])), [low(7), low(8)]);
        assert_eq!(addresses(words(&[64, 9, 1, 8])), [low(8)]);
        // Longer than it is, elsewhere, empty, and nothing at all.
        assert_eq!(addresses(words(&[32, u64::MAX, 7])), [low(7)]);
        assert!(addresses(words(&[u64::MAX, 1, 7])).is_empty());
        assert!(addresses(words(&[32, 0])).is_empty());
        assert!(addresses(words(&[])).is_empty());
        assert!(addresses(None).is_empty());
    }
}
