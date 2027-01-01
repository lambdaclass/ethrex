//! Fluid DEX pools, which keep their liquidity in Fluid's lending contract.
//!
//! The factory numbers its pools. Reserves follow from interest and from price ranges that can
//! shift, so the pools' own contracts are asked for them each block. What the lending contract
//! allows is read from its storage.

use crate::{
    Kind, Pool, QuoteError, State,
    ask::{Heard, More, NextBlock},
    asked::Pairs,
    hex,
    load::{View, index, low, mapping, read},
    many::each,
};
use ethrex_common::{Address, H160, H256, U256};
use ethrex_quote::{
    FluidPool,
    fluid::{FluidState, Limits, Reserves},
};
use std::sync::Arc;

const FACTORY: Address = H160(hex(b"91716c4eda1fb55e84bf8b4c7085f84285c19085"));
/// The contract that lends, and holds all tokens.
const LENDER: Address = H160(hex(b"52aa899454998be5b000ad077a46bbe360f4e497"));
/// How Fluid names ETH.
const ETH: Address = H160(hex(b"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"));

/// Selectors of `totalDexes()`, `getDexAddress(uint256)`, `constantsView()`,
/// `constantsView2()`, `getPricesAndExchangePrices()`, and `getCollateralReserves` and
/// `getDebtReserves`, which take five `uint256`.
const COUNT: [u8; 4] = hex(b"93656c17");
const ADDRESS: [u8; 4] = hex(b"12e366aa");
const CONSTANTS: [u8; 4] = hex(b"b7791bf2");
const SCALES: [u8; 4] = hex(b"1595cbd3");
const PRICES: [u8; 4] = hex(b"916cef4e");
const DEPOSITS: [u8; 4] = hex(b"6560abaa");
const DEBTS: [u8; 4] = hex(b"05d455a9");

/// Pools read from the factory at most.
const MAX_LISTED: u64 = 1_000;
/// Slots of the lender's totals and further settings, both mappings by token.
const TOTALS: u64 = 7;
const SETTINGS: u64 = 11;
/// Interest is counted in 1e-12.
const INTEREST_UNIT: u64 = 1_000_000_000_000;
/// One token, in the units pools count in.
const TOKEN: u64 = 1_000_000_000_000;
/// Shares of 1e-4.
const FULL: u64 = 10_000;

/// What never changes about a pool.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub address: Address,
    tokens: [Address; 2],
    scale: [(u128, u128); 2],
    /// Slots of the lender: what the pool supplied and borrowed of each token, and the state of
    /// each token.
    supplied: [H256; 2],
    borrowed: [H256; 2],
    markets: [H256; 2],
}

/// Pools followed so far.
#[derive(Clone, Debug, Default)]
pub(crate) struct Known {
    sources: Vec<Source>,
    /// Those that trade no pair followed so far.
    others: Vec<Source>,
    /// How many of the factory's pools have been looked at.
    listed: u64,
}

impl Known {
    /// Pools of the factory not looked at yet that trade one of `pairs`.
    pub fn search(
        &mut self,
        next: &mut NextBlock,
        view: &View,
        pairs: &Pairs,
    ) -> Result<Vec<Pool>, QuoteError> {
        let count = ask(next, FACTORY, COUNT, &[]).and_then(|words| words.first().copied());
        let count = count.unwrap_or_default().min(MAX_LISTED.into()).low_u64();
        let mut pools = Vec::new();
        while self.listed < count {
            self.listed += 1;
            let Some(source) = Source::ask(next, self.listed) else {
                continue;
            };
            if pairs.has(source.tokens[0], source.tokens[1]) {
                pools.extend(source.load(next, view)?);
                self.sources.push(source);
            } else {
                self.others.push(source);
            }
        }
        Ok(pools)
    }

    /// Follows the pools known to trade one of `pairs`, and gives them.
    pub fn listed(
        &mut self,
        next: &mut NextBlock,
        view: &View,
        pairs: &[(Address, Address)],
    ) -> Result<Vec<Pool>, QuoteError> {
        let pairs = Pairs::new(pairs);
        let ours = |source: &Source| pairs.has(source.tokens[0], source.tokens[1]);
        self.sources.extend(self.others.extract_if(.., |s| ours(s)));
        let mut pools = Vec::new();
        for source in self.sources.iter().filter(|source| ours(source)) {
            pools.extend(source.load(next, view)?);
        }
        Ok(pools)
    }

    /// Follows no pools but those of `pairs`.
    pub fn keep(&mut self, pairs: &Pairs) {
        let lost = |source: &mut Source| !pairs.has(source.tokens[0], source.tokens[1]);
        self.others.extend(self.sources.extract_if(.., lost));
    }

    pub fn addresses(&self) -> impl Iterator<Item = Address> {
        self.sources.iter().map(|source| source.address)
    }

    /// Follows some pools no more.
    pub fn forget(&mut self, which: impl Fn(Address) -> bool) {
        self.sources.retain(|source| !which(source.address));
    }

    pub fn sources(&self) -> impl Iterator<Item = &Source> {
        self.sources.iter()
    }

    /// The pools as of the head, without those that cannot trade.
    pub fn load(
        &self,
        next: &mut NextBlock,
        view: &View,
        more: Option<More>,
    ) -> Result<Vec<Pool>, QuoteError> {
        let pools = match more {
            Some(more) => {
                let sources = self.sources.iter().collect();
                each(sources, more, |next, source: &Source| {
                    source.load(next, view)
                })?
            }
            None => {
                let pools = self.sources.iter().map(|source| source.load(next, view));
                pools.collect::<Result<_, _>>()?
            }
        };
        Ok(pools.into_iter().flatten().collect())
    }
}

impl Source {
    /// The pool the factory gave a number.
    fn ask(next: &mut NextBlock, number: u64) -> Option<Self> {
        let address = to_address(*ask(next, FACTORY, ADDRESS, &[number.into()])?.first()?);
        let constants = ask(next, address, CONSTANTS, &[])?;
        let scales = ask(next, address, SCALES, &[])?;
        let slot = |i: usize| Some(H256(constants.get(i)?.to_big_endian()));
        let token = |i: usize| {
            let token = to_address(*constants.get(i)?);
            // ETH has address zero in quotes.
            Some(if token == ETH { Address::zero() } else { token })
        };
        let scale = |i: usize| {
            // Amounts are divided by both.
            let part = |i: usize| u128::try_from(*scales.get(i)?).ok().filter(|n| *n > 0);
            Some((part(i)?, part(i + 1)?))
        };
        Some(Self {
            address,
            tokens: [token(9)?, token(10)?],
            scale: [scale(0)?, scale(2)?],
            supplied: [slot(11)?, slot(13)?],
            borrowed: [slot(12)?, slot(14)?],
            markets: [slot(15)?, slot(16)?],
        })
    }

    /// The storage that the pool goes by.
    pub fn learn(&self, next: &mut NextBlock, view: &View) -> Result<Heard, QuoteError> {
        next.listen();
        self.load(next, view)?;
        Ok(next.heard().map(|mut slots| {
            slots.extend(self.reads().map(|(account, slot)| (account, Some(slot))));
            slots
        }))
    }

    /// What [`Self::load`] reads by itself.
    fn reads(&self) -> impl Iterator<Item = (Address, H256)> {
        let tokens = self.tokens.map(named);
        let totals = tokens.map(|token| mapping(token, index(TOTALS)));
        let settings = tokens.map(|token| mapping(token, index(SETTINGS)));
        let lender = [self.supplied, self.borrowed, self.markets, totals, settings];
        let lender = lender.into_iter().flatten().map(|slot| (LENDER, slot));
        lender.chain([(self.address, index(1))])
    }

    /// `None` if the pool cannot trade now.
    fn load(&self, next: &mut NextBlock, view: &View) -> Result<Option<Pool>, QuoteError> {
        let settings = read(view, self.address, index(1))?;
        let (deposits, debts) = (settings.bit(0), settings.bit(1));
        let hook = !low(settings >> 142, 30).is_zero();
        // A hook can refuse a swap for reasons of its own. None has one so far.
        if settings.bit(255) || hook || !(deposits || debts) {
            return Ok(None);
        }
        let Some(prices) = self.prices(next) else {
            return Ok(None);
        };
        let [center, high, low_end, middle] = [1, 2, 3, 4].map(|i| prices[i]);
        let (lent, owed) = ([prices[5], prices[7]], [prices[6], prices[8]]);
        let mut half = |on: bool, question, interest: [U256; 2], skip: usize| {
            if !on {
                return Some(None);
            }
            let range = [middle, high, low_end, interest[0], interest[1]];
            let words = ask(next, self.address, question, &range)?;
            let word = |i: usize| u128::try_from(*words.get(skip + i)?).ok();
            Some(Some(Reserves {
                real: [word(0)?, word(1)?],
                imaginary: [word(2)?, word(3)?],
            }))
        };
        let Some(deposits) = half(deposits, DEPOSITS, lent, 0) else {
            return Ok(None);
        };
        // The debts themselves come first here.
        let Some(debts) = half(debts, DEBTS, owed, 2) else {
            return Ok(None);
        };
        let mut limits = Vec::with_capacity(2);
        for i in 0..2 {
            // From here on a swap checks how much of the token bought is lent out.
            let most = low(settings >> (228 + 10 * i), 10).low_u64() * 10;
            let limit = self.limits(view, i, next.time(), [lent[i], owed[i]], most)?;
            let Some(limit) = limit else {
                return Ok(None);
            };
            limits.push(limit);
        }
        let fee = low(settings >> 2, 17).low_u32();
        let state = FluidState {
            deposits,
            debts,
            center_price: to_ruint(center),
            last_price: to_ruint(prices[0]),
            fee,
            cut: low(settings >> 19, 7).low_u32(),
            scale: self.scale,
            limits: [limits[0], limits[1]],
        };
        let [token0, token1] = self.tokens;
        Ok(FluidPool::new(state).map(|pool| Pool {
            address: self.address,
            token0,
            token1,
            kind: Kind::Fluid { fee },
            state: State::Fluid(Arc::new(pool)),
        }))
    }

    /// The price after the last swap, the center, both ends and the middle of its range, and
    /// the interest so far on each token lent and borrowed. The contract reverts with these.
    fn prices(&self, next: &mut NextBlock) -> Option<Vec<U256>> {
        let answer = next.call(self.address, PRICES.to_vec())?.err()?;
        let words = words(answer.get(4..)?);
        (words.len() == 9).then_some(words)
    }

    /// What the lender lets the pool do with token `i`. `most` is the share of the token, in
    /// 1e-4, that the pool lets be lent out. `None` if the token cannot be used.
    ///
    /// The lender weighs that share after a swap and only at times. Here it is held to always,
    /// so that no swap is quoted that could be refused.
    fn limits(
        &self,
        view: &View,
        i: usize,
        time: u64,
        interest: [U256; 2],
        most: u64,
    ) -> Result<Option<Limits>, QuoteError> {
        let supplied = read(view, LENDER, self.supplied[i])?;
        let borrowed = read(view, LENDER, self.borrowed[i])?;
        let market = read(view, LENDER, self.markets[i])?;
        let Some(least) = least_amount(market) else {
            return Ok(None);
        };
        let token = named(self.tokens[i]);
        let totals = read(view, LENDER, mapping(token, index(TOTALS)))?;
        let mut most = most.min(FULL);
        if market.bit(249) {
            let settings = read(view, LENDER, mapping(token, index(SETTINGS)))?;
            most = most.min(low(settings, 14).low_u64());
        }
        let grown = |amount: U256, side: usize| amount * interest[side] / INTEREST_UNIT;
        // Kept apart: what earns or costs interest, and what does not.
        let totals = [0, 64, 128, 192].map(|at| packed(totals >> at, 64));
        let supply = grown(totals[0], 0) + totals[1];
        let debt = grown(totals[2], 1) + totals[3];
        let room = (supply * most / FULL).saturating_sub(debt);
        // An amount of the pool's own, by whether it bears interest. No single change may
        // take out more than half of all there is, unless it is small.
        let own = |word: U256, amount: U256, side: usize| {
            let bears = word.bit(0);
            let all = totals[2 * side + usize::from(!bears)];
            let most = (all / 2).max(U256::one() << 80);
            let value = |raw| if bears { grown(raw, side) } else { raw };
            (value(amount), value(amount.min(most)))
        };
        // The top bits stop a user: 1 for taking out deposits and paying back, 3 for depositing
        // and borrowing, 2 for all.
        let open = |word: U256, stop: u32, amount: U256| {
            let stopped = low(word >> 254, 2).low_u32();
            let stopped = word.is_zero() || stopped == 2 || stopped == stop;
            if stopped { 0 } else { to_u128(amount) }
        };
        let (_, withdraw) = own(supplied, withdrawable(supplied, time), 0);
        let (borrow, _) = own(borrowed, borrowable(borrowed, time), 1);
        let (_, pay_back) = own(borrowed, packed(borrowed >> 1, 64), 1);
        // A check whose source is not public refuses to leave a debt of about a fifth of a
        // token. Leave a whole one.
        let (num, den) = self.scale[i];
        let whole = U256::from(TOKEN) * U256::from(den) / U256::from(num);
        Ok(Some(Limits {
            deposit: open(supplied, 3, U256::MAX),
            withdraw: open(supplied, 1, withdraw.min(room)),
            borrow: open(borrowed, 3, borrow.min(room)),
            pay_back: open(borrowed, 1, pay_back.saturating_sub(whole)),
            least,
        }))
    }
}

/// A token as the lender names it.
fn named(token: Address) -> H256 {
    H256::from(if token.is_zero() { ETH } else { token })
}

/// How much of a user's supply may leave. The part that may grows with time since the last
/// change, up to a share of the supply.
fn withdrawable(word: U256, time: u64) -> U256 {
    let supply = packed(word >> 1, 64);
    let last = packed(word >> 65, 64);
    if last.is_zero() {
        return supply;
    }
    let (all, so_far) = growth(word, supply, time);
    let stays = last.saturating_sub(so_far).max(supply - all);
    supply.saturating_sub(stays)
}

/// How much more a user may borrow. The limit grows with time since the last change too.
fn borrowable(word: U256, time: u64) -> U256 {
    let debt = packed(word >> 1, 64);
    let last = packed(word >> 65, 64);
    let (base, most) = (packed(word >> 200, 18), packed(word >> 218, 18));
    let (all, so_far) = growth(word, debt, time);
    let full = debt + all;
    let limit = if full < base {
        base
    } else {
        (last + so_far).min(full).min(most)
    };
    limit.saturating_sub(debt)
}

/// The smallest amount of a token the lender moves. `None` if it has stopped some use of the
/// token, or lacks its settings.
fn least_amount(market: U256) -> Option<u128> {
    let decimals = low(market >> 44, 5).low_u32();
    let digits = low(market >> 49, 5).low_u32();
    let known = (6..=18).contains(&decimals) && decimals != 10;
    if !known || !(market >> 252).is_zero() {
        return None;
    }
    let digits = match digits {
        0 => decimals.saturating_sub(6).max(3),
        digits => digits,
    };
    10u128.checked_pow(digits)
}

/// By how much a limit can grow from `amount`, in all and until `time`.
fn growth(word: U256, amount: U256, time: u64) -> (U256, U256) {
    let changed = low(word >> 129, 33).low_u64();
    let share = low(word >> 162, 14).min(FULL.into());
    let duration = low(word >> 176, 24);
    let all = amount * share / FULL;
    let gone = U256::from(time.saturating_sub(changed));
    (all, (all * gone).checked_div(duration).unwrap_or_default())
}

/// A number kept as digits and, in the lowest eight bits, how far to shift them.
fn packed(word: U256, bits: usize) -> U256 {
    let word = low(word, bits);
    (word >> 8) << low(word, 8)
}

/// What a contract answers to a question, by words. `None` if it reverts.
fn ask(next: &mut NextBlock, to: Address, question: [u8; 4], values: &[U256]) -> Option<Vec<U256>> {
    let mut input = question.to_vec();
    input.extend(values.iter().flat_map(|value| value.to_big_endian()));
    Some(words(&next.call(to, input)?.ok()?))
}

fn words(bytes: &[u8]) -> Vec<U256> {
    bytes
        .as_chunks::<32>()
        .0
        .iter()
        .map(|word| U256::from_big_endian(word))
        .collect()
}

fn to_address(word: U256) -> Address {
    Address::from(H256(word.to_big_endian()))
}

fn to_ruint(word: U256) -> ruint::aliases::U256 {
    ruint::aliases::U256::from_be_bytes(word.to_big_endian())
}

fn to_u128(amount: U256) -> u128 {
    u128::try_from(amount).unwrap_or(u128::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Half more over an hour from time 1,000, from 100 up to 900.
    fn word(debt: u64, last: u64) -> U256 {
        let small = |n: u64| U256::from(n) << 8;
        (small(debt) << 1)
            | (small(last) << 65)
            | (U256::from(1_000) << 129)
            | (U256::from(5_000) << 162)
            | (U256::from(3_600) << 176)
            | (small(100) << 200)
            | (small(900) << 218)
    }

    #[test]
    fn limits_grow_with_time() {
        // Below the base limit, time does not matter.
        assert_eq!(borrowable(word(60, 100), 1_000), 40.into());
        // Then half of the debt more over an hour, and never past the most.
        assert_eq!(borrowable(word(200, 210), 1_000), 10.into());
        assert_eq!(borrowable(word(200, 210), 1_000 + 1_800), 60.into());
        assert_eq!(borrowable(word(200, 210), 1_000 + 3_600), 100.into());
        assert_eq!(borrowable(word(800, 800), 1_000 + 3_600), 100.into());
        // Deposits: all of it without a limit, else up to half of it over an hour.
        assert_eq!(withdrawable(word(200, 0), 1_000), 200.into());
        assert_eq!(withdrawable(word(200, 190), 1_000), 10.into());
        assert_eq!(withdrawable(word(200, 190), 1_000 + 1_800), 60.into());
        assert_eq!(withdrawable(word(200, 190), 1_000 + 7_200), 100.into());
    }

    #[test]
    fn knows_the_least_amounts() {
        let market =
            |decimals: u64, digits: u64| U256::from(decimals) << 44 | U256::from(digits) << 49;
        assert_eq!(least_amount(market(18, 0)), Some(10u128.pow(12)));
        assert_eq!(least_amount(market(8, 0)), Some(1_000));
        assert_eq!(least_amount(market(6, 4)), Some(10_000));
        assert_eq!(least_amount(market(10, 0)), None);
        assert_eq!(least_amount(market(6, 4) | U256::one() << 253), None);
    }

    #[test]
    fn unpacks_numbers() {
        assert_eq!(packed((U256::from(5) << 8) | U256::from(3), 64), 40.into());
        assert_eq!(packed(U256::from(1) << 64, 64), U256::zero());
    }
}
