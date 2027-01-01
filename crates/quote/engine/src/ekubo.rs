//! Finding and reading the pools of Ekubo. One contract holds those of V3, and one those of V2,
//! which swap alike.
//!
//! A pool's id is a hash of its tokens and settings, and no contract tells the settings of an id.
//! So the engine tries the usual ones, takes those of new pools from their first event, and for
//! others looks in the calldata of the transactions that swap in them: somebody has to tell the
//! contract, and the hash tells whether it is right.
//!
//! Where the contract keeps things was worked out from its storage and events.

use crate::{
    Kind, Pool, QuoteError, State, WETH,
    asked::Pairs,
    crowd::{Going, Keys, Rank},
    hex,
    load::{View, index, low, mapping, read},
};
use ethrex_common::{Address, H160, H256, U256, types::Log, utils::keccak};
use ethrex_quote::{
    ekubo::{EkuboPool, EkuboState, MAX_TICK, unpack_price},
    v3::Ticks,
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

pub(crate) const CORE: Address = H160(hex(b"00000000000014aa86c5d3c41765bb24e11bd701"));
pub(crate) const CORE_V2: Address = H160(hex(b"e0e0e08a6a4b9dc7bd67bcb7aade5cf48157d444"));
/// The event of a new pool: its id, tokens, settings, tick and price.
const INITIALIZED: H256 = H256(hex(
    b"5e4688b340694b7c7fd30047fd082117dc46e32acfbf81a44bb1fac0ae65154d",
));
/// The event of a position that grew or shrank: its owner, the pool's id, and more.
pub(crate) const POSITION_UPDATED: H256 = H256(hex(
    b"704b3ab4a76158ad4d66625a2a43be81edbffd24630e8fde5174e97035370a07",
));
pub(crate) const POSITION_UPDATED_V2: H256 = H256(hex(
    b"a2d4008be4187c63684f323788e131e1370dbc2205499befe2834005a00c792c",
));
/// Swaps have an event without topics: the caller, the pool's id, and more, tightly packed.
const SWAP_EVENT: usize = 116;
/// An extension that writes prices down before each swap and changes nothing about it.
const ORACLE: Address = H160(hex(b"517e506700271aea091b02f42756f5e174af5230"));
/// In the first byte of an extension's address: whether it runs before and after swaps.
const SWAP_CALLS: u8 = 1 << 6 | 1 << 5;

/// Mappings of V2: the state of each pool, and by pool and then by number its ticks and its bitmap.
const STATES_V2: u64 = 2;
const TICKS_V2: u64 = 5;
const BITMAP_V2: u64 = 7;
/// In V3, from a pool's id to the slots of its ticks and of its bitmap.
const TICKS: H256 = H256(hex(
    b"435a5eb89a296820174331cf5a3902d9fca683928d56726d8e7acd6efb28c568",
));
const BITMAP: H256 = H256(hex(
    b"3def450d0010a2fef515ce5eba4b363b5a0f42fdd4c53e1c737975db05a2e3a5",
));
/// Added to a tick, in spacings, to find its bit.
const FIRST_BIT: i32 = 89_421_695;
/// Ticks loaded on each side of the price: a price change of about 65%, as for V3.
const REACH: i32 = 500_000;
/// Words of the bitmap read on each side at most.
const MOST_WORDS: i32 = 100;
/// Bytes of calldata looked through for the settings of one pool.
const MOST_CALLDATA: usize = 16_384;
/// Tokens of a transaction that one of its pools may be of.
const MOST_TOKENS: usize = 12;

/// Ids worked out from the calldata of one block at most: a few milliseconds.
pub(crate) const MOST_HASHES: usize = 20_000;
/// Times that the settings of a pool are looked for. Not every transaction shows them.
const MOST_LOOKS: u8 = 5;
/// Pools of unknown settings remembered at most.
const MOST_LOOKED: usize = 50_000;
/// Pools followed for a pair of tokens at most. Anybody can make more.
pub(crate) const MOST_OF_A_PAIR: usize = 100;
/// Fee and spacing of V2's busiest pool.
const USUAL_V2: [[u8; 12]; 1] = [hex(b"000053e2d6238da300000032")];
/// Fees, in parts of 2^64, and types that most pools of V3 have.
const USUAL: [[u8; 12]; 19] = [
    hex(b"000053e2d6238da480000032"),
    hex(b"0001f75104d551d780000019"),
    hex(b"0001f75104d551d780000064"),
    hex(b"000346dc5d63886680000032"),
    hex(b"000346dc5d63886680000064"),
    hex(b"000346dc5d638866800000c8"),
    hex(b"00053e2d6238da3c80000032"),
    hex(b"0005e5f30e7ff58480000032"),
    hex(b"00068db8bac710cb800000c8"),
    hex(b"000d1b71758e2196800000c8"),
    hex(b"0020c49ba5e353f7800003e8"),
    hex(b"0020c49ba5e353f8800003e8"),
    hex(b"0020c49ba5e353f88000137c"),
    hex(b"004189374bc6a7f0800003e8"),
    hex(b"004189374bc6a7f08000137c"),
    hex(b"00c49ba5e353f7ce00000000"),
    hex(b"00c49ba5e353f7ce8000175e"),
    hex(b"0147ae147ae147ae8000137c"),
    hex(b"028f5c28f5c28f5c80004d5a"),
];

/// What defines a pool. `config` is its extension, its fee and its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    core: Address,
    token0: Address,
    token1: Address,
    config: H256,
}

#[derive(Default)]
pub(crate) struct Known {
    /// The settings of every pool that can be quoted, whatever its tokens.
    pub keys: Keys<Key>,
    /// How often each other id was looked up.
    looked: HashMap<H256, u8>,
}

impl Known {
    /// The [`name`] of the pool in a log, if its settings are not known and worth looking for.
    pub fn new_id(&mut self, log: &Log) -> Option<H256> {
        let id = named_in(log).filter(|id| !self.keys.contains_key(id))?;
        // This one has the settings in it.
        if log.topics.first() == Some(&INITIALIZED) {
            return Some(id);
        }
        if self.looked.len() >= MOST_LOOKED && !self.looked.contains_key(&id) {
            self.looked.clear();
        }
        let looked = self.looked.entry(id).or_default();
        *looked = looked.saturating_add(1);
        (*looked <= MOST_LOOKS).then_some(id)
    }
}

/// What tells a pool from all others: the same settings have the same id in both contracts.
pub(crate) fn name(core: Address, id: H256) -> H256 {
    if core == CORE_V2 {
        return H256(id.0.map(|byte| !byte));
    }
    id
}

/// The [`name`] of the pool that a log of the core contract is about.
pub(crate) fn named_in(log: &Log) -> Option<H256> {
    pool_in(log).map(|id| name(log.address, id))
}

/// The pools whose settings a transaction has in its calldata, by [`name`]: somebody has to tell the
/// contract. Most of what comes out is no pool at all.
pub(crate) struct Told(HashMap<H256, Key>);

impl Told {
    /// `tokens` are those that moved in the transaction. `hashes` is how many may still be worked
    /// out, so that nobody can keep the node busy with calldata made for it.
    pub fn new(data: &[u8], tokens: &[Address], hashes: &mut usize) -> Self {
        let mut tokens = tokens.to_vec();
        tokens.push(Address::zero());
        tokens.sort_unstable();
        tokens.dedup();
        let mut told = HashMap::new();
        if tokens.len() < 2 || tokens.len() > MOST_TOKENS || *hashes == 0 {
            return Self(told);
        }
        let data = data.get(..MOST_CALLDATA).unwrap_or(data);
        // In most places there is something else, that no pool can have. Those without an extension
        // come first.
        let configs = data.windows(32).map(H256::from_slice);
        let sane = |config: &H256| {
            [CORE, CORE_V2]
                .iter()
                .any(|core| kind(*core, *config).is_some())
        };
        for config in configs.filter(sane).collect::<BTreeSet<_>>() {
            for core in [CORE, CORE_V2] {
                if kind(core, config).is_none() {
                    continue;
                }
                for (i, token0) in tokens.iter().enumerate() {
                    for token1 in tokens.iter().skip(i + 1) {
                        let Some(left) = hashes.checked_sub(1) else {
                            return Self(told);
                        };
                        *hashes = left;
                        let key = Key {
                            core,
                            token0: *token0,
                            token1: *token1,
                            config,
                        };
                        told.insert(key.name(), key);
                    }
                }
            }
        }
        Self(told)
    }

    pub fn get(&self, name: H256) -> Option<Key> {
        self.0.get(&name).copied()
    }
}

/// The id of the pool that a log of the core contract is about.
pub(crate) fn pool_in(log: &Log) -> Option<H256> {
    if ![CORE, CORE_V2].contains(&log.address) {
        return None;
    }
    let at = match log.topics.first() {
        None if log.data.len() == SWAP_EVENT => 20,
        Some(topic) if *topic == INITIALIZED => 0,
        Some(topic) if [POSITION_UPDATED, POSITION_UPDATED_V2].contains(topic) => 32,
        _ => return None,
    };
    log.data.get(at..at + 32).map(H256::from_slice)
}

/// The slot some way after another.
fn past(slot: H256, by: U256) -> H256 {
    let (sum, _) = U256::from_big_endian(&slot.0).overflowing_add(by);
    H256(sum.to_big_endian())
}

fn signed(n: i32) -> U256 {
    let size = U256::from(n.unsigned_abs());
    if n < 0 {
        (!size).overflowing_add(U256::one()).0
    } else {
        size
    }
}

/// The slot with the price, tick and liquidity of a pool.
pub(crate) fn price_slot(core: Address, id: H256) -> H256 {
    if core == CORE_V2 {
        return mapping(id, index(STATES_V2));
    }
    id
}

/// The slot with something numbered that a pool has.
fn slot(core: Address, id: H256, [v3, v2]: [H256; 2], number: i32) -> H256 {
    if core == CORE_V2 {
        return mapping(H256(signed(number).to_big_endian()), mapping(id, v2));
    }
    past(past(id, U256::from_big_endian(&v3.0)), signed(number))
}

fn tick_slot(core: Address, id: H256, tick: i32) -> H256 {
    slot(core, id, [TICKS, index(TICKS_V2)], tick)
}

fn bitmap_slot(core: Address, id: H256, word: i32) -> H256 {
    slot(core, id, [BITMAP, index(BITMAP_V2)], word)
}

/// Price, tick and liquidity.
pub(crate) fn price(
    view: &View,
    core: Address,
    id: H256,
) -> Result<(ruint::aliases::U256, i32, u128), QuoteError> {
    let word = read(view, core, price_slot(core, id))?;
    // Both pack the same three, in opposite order.
    let [price, tick, liquidity] = if core == CORE_V2 {
        [word, word >> 96, word >> 128]
    } else {
        [word >> 160, word >> 128, word]
    };
    let price = unpack_price(low(price, 96).low_u128());
    Ok((price, tick.low_u32() as i32, liquidity.low_u128()))
}

impl Key {
    /// The settings most pools of a pair use. A pair with WETH also trades ETH itself.
    pub fn usual((token0, token1): &(Address, Address)) -> impl Iterator<Item = Self> + use<> {
        let mut pairs = vec![(*token0, *token1)];
        if *token0 == WETH {
            pairs.push((Address::zero(), *token1));
        } else if *token1 == WETH {
            pairs.push((Address::zero(), *token0));
        }
        pairs.into_iter().flat_map(|(token0, token1)| {
            let plain = USUAL
                .iter()
                .map(|settings| (CORE, Address::zero(), settings));
            let old = USUAL_V2
                .iter()
                .map(|settings| (CORE_V2, Address::zero(), settings));
            let all = plain.chain([(CORE, ORACLE, &[0; 12])]).chain(old);
            all.map(move |(core, extension, settings)| Self {
                core,
                token0,
                token1,
                config: config(extension, settings),
            })
        })
    }

    pub fn from_initialized(log: &Log) -> Option<Self> {
        let word = |i: usize| log.data.get(32 * i..32 * (i + 1)).map(H256::from_slice);
        if log.topics.first() != Some(&INITIALIZED) {
            return None;
        }
        Some(Self {
            core: log.address,
            token0: word(1)?.into(),
            token1: word(2)?.into(),
            config: word(3)?,
        })
    }

    /// Whether its settings are among those that are always looked for.
    pub fn is_usual(&self) -> bool {
        let settings = &self.config.0[20..];
        let has = |usual: &[[u8; 12]]| usual.iter().any(|usual| usual == settings);
        let extension = Address::from_slice(&self.config.0[..20]);
        if extension == ORACLE {
            return self.core == CORE && settings.iter().all(|byte| *byte == 0);
        }
        let usual: &[_] = if self.core == CORE { &USUAL } else { &USUAL_V2 };
        extension.is_zero() && has(usual)
    }

    pub fn id(&self) -> H256 {
        let words = [self.token0.into(), self.token1.into(), self.config];
        keccak(words.map(|word: H256| word.0).concat())
    }

    pub fn name(&self) -> H256 {
        name(self.core, self.id())
    }

    /// Which pools to rather follow where there are too many: those with usual settings, and then
    /// those with the most liquidity, for what it is at their price.
    pub fn rank(&self, view: &View, going: &Going) -> Result<Rank, QuoteError> {
        let (price, _, liquidity) = price(view, self.core, self.id())?;
        let there = !price.is_zero();
        let depth = match there {
            true => going.depth(self.tokens(), f64::from(price) / 2f64.powi(128), liquidity),
            false => 0,
        };
        Ok((there && self.is_usual(), depth, self.name()))
    }

    pub fn tokens(&self) -> (Address, Address) {
        (self.token0, self.token1)
    }

    /// Whether swaps follow rules known here. If not, there is no point in reading its state.
    pub fn plain(&self) -> bool {
        kind(self.core, self.config).is_some()
    }

    /// Whether the pool trades one of our pairs.
    pub fn wanted(&self, pairs: &Pairs) -> bool {
        pairs.has(self.token0, self.token1)
    }

    /// The pool as it stands. `None` if it has no price yet, or rules not followed here.
    pub fn load(&self, view: &View) -> Result<Option<Pool>, QuoteError> {
        let Some(kind) = kind(self.core, self.config) else {
            return Ok(None);
        };
        let Some(state) = load(view, self.core, self.id(), kind)? else {
            return Ok(None);
        };
        let (extension, fee, spacing) = kind;
        Ok(Some(Pool {
            address: self.core,
            token0: self.token0,
            token1: self.token1,
            kind: Kind::Ekubo {
                id: self.id(),
                fee,
                spacing,
                extension,
            },
            state: State::Ekubo(state),
        }))
    }
}

fn config(extension: Address, settings: &[u8; 12]) -> H256 {
    let mut config = H256::zero();
    config.0[..20].copy_from_slice(&extension.0);
    config.0[20..].copy_from_slice(settings);
    config
}

/// Extension, fee and tick spacing, zero for liquidity over all prices. `None` where swaps do not
/// go by these alone.
fn kind(core: Address, config: H256) -> Option<(Address, u64, i32)> {
    let extension = Address::from_slice(&config.0[..20]);
    let old = core == CORE_V2;
    let calm = extension == ORACLE || extension.0[0] & SWAP_CALLS == 0;
    // Extensions of V2 tell what they do in other ways.
    if old && !extension.is_zero() || !old && !calm {
        return None;
    }
    let word = U256::from_big_endian(&config.0);
    let fee = (word >> 32).low_u64();
    // The contract takes any fee, but what takes more than half cannot be quoted.
    if fee > 1 << 63 {
        return None;
    }
    let spacing = match word.low_u32() {
        0 => 0,
        spacing if old => i32::try_from(spacing).ok()?,
        // The rest are pools with their liquidity around one price.
        kind if kind >> 31 == 0 => return None,
        kind => i32::try_from(kind & (u32::MAX >> 1)).ok()?,
    };
    let sane = spacing <= MAX_TICK && (spacing > 0 || word.low_u32() == 0);
    sane.then_some((extension, fee, spacing))
}

/// Reads a pool again, ticks and all.
pub(crate) fn load(
    view: &View,
    core: Address,
    id: H256,
    (_, fee, spacing): (Address, u64, i32),
) -> Result<Option<EkuboPool>, QuoteError> {
    let odd = || QuoteError::Inconsistent(core);
    let (sqrt_price, tick, liquidity) = price(view, core, id)?;
    // Without a price, or sold out: then the tick is one past the last.
    if sqrt_price.is_zero() || tick.unsigned_abs() > MAX_TICK.unsigned_abs() {
        return Ok(None);
    }
    if spacing == 0 {
        let state = EkuboState::over_all(sqrt_price, tick, liquidity, fee);
        let pool = state.and_then(|state| EkuboPool::new(&state));
        return pool.map(Some).ok_or_else(odd);
    }
    let word_of = |tick: i32| (tick.div_euclid(spacing) + FIRST_BIT).div_euclid(256);
    let here = word_of(tick);
    let first = word_of(tick.saturating_sub(REACH).max(-MAX_TICK)).max(here - MOST_WORDS);
    let last = word_of(tick.saturating_add(REACH).min(MAX_TICK)).min(here + MOST_WORDS);
    let mut list = Vec::new();
    for word in first..=last {
        let bits = read(view, core, bitmap_slot(core, id, word))?;
        if bits.is_zero() {
            continue;
        }
        for bit in (0..256).filter(|bit| bits.bit(*bit as usize)) {
            let tick = (word * 256 + bit - FIRST_BIT)
                .checked_mul(spacing)
                .ok_or_else(odd)?;
            let info = read(view, core, tick_slot(core, id, tick))?;
            // Above is all the liquidity that starts or ends there.
            if (info >> 128).is_zero() {
                return Err(odd());
            }
            list.push((tick, info.low_u128() as i128));
        }
    }
    let edge = |bit: i32| i64::from(bit - FIRST_BIT) * i64::from(spacing);
    let within = |tick: i64| tick.clamp((-MAX_TICK).into(), MAX_TICK.into()) as i32;
    let state = EkuboState {
        sqrt_price,
        tick,
        liquidity,
        fees: [fee; 2],
        ticks: Arc::new(Ticks {
            spacing,
            lo: within(edge(first * 256)),
            hi: within(edge(last * 256 + 255)),
            list,
        }),
    };
    EkuboPool::new(&state).map(Some).ok_or_else(odd)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USDC: Address = H160(hex(b"a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"));
    const USDT: Address = H160(hex(b"dac17f958d2ee523a2206206994597c13d831ec7"));

    #[test]
    fn ids_are_those_of_mainnet() {
        let id = H256(hex(
            b"de39735c66c6f51669c80e1fde362e42a1b1b927d49dee8d6577765a4e4d38c6",
        ));
        let oracle = H256(hex(
            b"40f28acb8adc041aa51c8db8f21a9ccac0ee359075b01e1b432c238bb4e6c7eb",
        ));
        let usual: Vec<_> = Key::usual(&(USDC, WETH)).map(|key| key.id()).collect();
        assert!(usual.contains(&id) && usual.contains(&oracle));
        let old = H256(hex(
            b"ca5b3ef9770bb95940bd4e0bff5ead70a5973d904a8b370b52147820e61a2ff6",
        ));
        assert!(Key::usual(&(USDC, USDT)).any(|key| key.core == CORE_V2 && key.id() == old));
    }

    #[test]
    fn finds_settings_in_calldata() {
        let key = Key::usual(&(USDC, WETH)).last().unwrap();
        let mut data = vec![0x80; 77];
        data.extend(key.config.0);
        data.extend([3; 9]);
        let tokens = [WETH, USDC];
        let find = |data: &[u8], tokens: &[Address], mut hashes| {
            Told::new(data, tokens, &mut hashes).get(key.name())
        };
        assert_eq!(find(&data, &tokens, 1_000), Some(key));
        assert_eq!(find(&data, &[WETH], 1_000), None);
        assert_eq!(find(&data[..100], &tokens, 1_000), None);
        assert_eq!(find(&data, &tokens, 0), None);
        // Calldata made to look like settings all over takes no more than it may.
        let mut seed = 1u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as u8 % 6
        };
        // The type has its first bit set, and a fee that can be quoted has not.
        let hostile = (0..16_384).map(|i| noise() | if i / 8 % 2 == 1 { 0x80 } else { 0 });
        let hostile: Vec<u8> = hostile.collect();
        let tokens: Vec<_> = (1..11).map(Address::from_low_u64_be).collect();
        let mut hashes = 5_000;
        assert!(Told::new(&hostile, &tokens, &mut hashes).0.len() <= 5_000);
        assert_eq!(hashes, 0);
    }

    #[test]
    fn gives_up_on_pools_that_do_not_show() {
        let mut known = Known::default();
        let mut log = Log {
            address: CORE,
            topics: vec![],
            data: vec![7; SWAP_EVENT].into(),
        };
        let looks = (0..20).filter(|_| known.new_id(&log).is_some());
        assert_eq!(looks.count(), usize::from(MOST_LOOKS));
        for i in 0..60_000u32 {
            let mut data = vec![0; SWAP_EVENT];
            data[20..24].copy_from_slice(&i.to_be_bytes());
            log.data = data.into();
            known.new_id(&log);
        }
        assert!(known.looked.len() <= MOST_LOOKED);
        // A log with the settings in it is always looked at, however often others were not enough.
        log.data = vec![7; SWAP_EVENT].into();
        while known.new_id(&log).is_some() {}
        log.topics = vec![INITIALIZED];
        log.data = vec![7; 128].into();
        assert!(known.new_id(&log).is_some());
    }

    /// A pool over all prices has the same id in both contracts.
    #[test]
    fn tells_the_same_settings_in_both_contracts_apart() {
        let tokens = [WETH, Address::from_low_u64_be(7)];
        let mut settings = [0; 12];
        settings[7] = 1;
        let config = config(Address::zero(), &settings);
        let told = Told::new(&config.0, &tokens, &mut 1_000);
        for core in [CORE, CORE_V2] {
            let (token0, token1) = (tokens[1], tokens[0]);
            let key = Key {
                core,
                token0,
                token1,
                config,
            };
            assert_eq!(told.get(name(core, key.id())), Some(key));
        }
    }

    #[test]
    fn leaves_out_pools_with_rules_of_their_own() {
        let settings = &USUAL[0];
        let [none, before, positions] = [0, 1 << 6, 1 << 4].map(|first| {
            let mut extension = Address::zero();
            extension.0[0] = first;
            kind(CORE, config(extension, settings))
        });
        assert!(none.is_some() && before.is_none() && positions.is_some());
        assert_eq!(kind(CORE, config(ORACLE, &[0; 12])), Some((ORACLE, 0, 0)));
        // Any pool that is taken can be quoted, so none is read in vain.
        let with_fee = |fee: u64| {
            let mut settings = [0; 12];
            settings[..8].copy_from_slice(&fee.to_be_bytes());
            kind(CORE, config(Address::zero(), &settings))
        };
        for (fee, good) in [
            (0, true),
            (1 << 63, true),
            ((1 << 63) + 1, false),
            (u64::MAX, false),
        ] {
            assert_eq!(with_fee(fee).is_some(), good, "{fee}");
            let price = ethrex_quote::ekubo::sqrt_price_at_tick(0).unwrap();
            let state = EkuboState::over_all(price, 0, 1_000_000, fee).unwrap();
            assert_eq!(EkuboPool::new(&state).is_some(), good, "{fee}");
        }
        // Liquidity around one price.
        assert_eq!(
            kind(
                CORE,
                config(Address::zero(), &hex(b"0083126e978d4fdf0f000000"))
            ),
            None
        );
    }

    #[test]
    fn slots_are_those_of_mainnet() {
        let slot = |id: H256, tick| tick_slot(CORE, id, tick).0;
        assert_eq!(slot(H256::zero(), 0), TICKS.0);
        assert_eq!(slot(H256::zero(), -1)[31], TICKS.0[31] - 1);
        assert_eq!(
            bitmap_slot(CORE, H256::from_low_u64_be(1), 2).0[31],
            BITMAP.0[31] + 3
        );
    }
}
