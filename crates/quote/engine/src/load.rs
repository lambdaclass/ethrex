//! Reads the state of Uniswap pools and their relatives straight from contract storage.

use crate::{Exchange, Kind, QuoteError};
use ethrex_common::{
    Address, H256, U256, seeded_hash::SeededHashMap, types::AccountUpdate, utils::keccak,
};
use ethrex_quote::{
    V2Pool, V3Pool,
    v3::{Fees, Ticks, V3State, v4_fees},
};
use ethrex_storage::StateView;
use std::{collections::BTreeMap, sync::Arc};

const MAX_TICK: i32 = 887_272;
/// Ticks loaded on each side of the price, rounded out to whole bitmap words. 5000 ticks is a
/// price change of about 65%.
const REACH: i32 = 5_000;

/// Storage slots of the V3 pool contract: price, liquidity, ticks and tick bitmap.
const V3_SLOTS: [u64; 4] = [0, 4, 5, 6];
/// PancakeSwap keeps a wider protocol fee, which takes a slot of its own.
const PANCAKE_SLOTS: [u64; 4] = [0, 5, 6, 7];
/// These pools are proxies, so what V3 has in its code comes first.
const SLIPSTREAM_SLOTS: [u64; 4] = [6, 13, 14, 15];
/// Storage slot of the V2 pair holding both reserves.
const RESERVES: u64 = 8;
/// Storage slot of the V4 pool manager's mapping of pools.
const V4_POOLS: u64 = 6;

/// Slot of `mapping[key]` for the mapping declared at `slot`.
pub(crate) fn mapping(key: H256, slot: H256) -> H256 {
    keccak([key.0, slot.0].concat())
}

pub(crate) fn index(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

/// A signed key, sign-extended to 32 bytes as Solidity does.
fn signed(n: i32) -> H256 {
    let mut bytes = [if n < 0 { 0xff } else { 0 }; 32];
    bytes[28..].copy_from_slice(&n.to_be_bytes());
    H256(bytes)
}

/// The state of a block, with the changes of transactions run on top.
pub(crate) struct View {
    state: StateView,
    /// Seeded: contracts choose their slots.
    changes: SeededHashMap<Address, Changes>,
}

#[derive(Default)]
struct Changes {
    slots: SeededHashMap<H256, U256>,
    /// Its code or all of its storage went or came.
    replaced: bool,
    /// The account itself changed, such as its ETH.
    account: bool,
}

impl View {
    pub fn new(state: StateView, changes: &[AccountUpdate]) -> Self {
        let changes = changes.iter().filter_map(|account| {
            let replaced = account.removed || account.removed_storage || account.code.is_some();
            let slots = account.added_storage.clone();
            let itself = replaced || account.info.is_some();
            let changes = Changes {
                slots,
                replaced,
                account: itself,
            };
            let changed = itself || !changes.slots.is_empty();
            changed.then_some((account.address, changes))
        });
        Self {
            state,
            changes: changes.collect(),
        }
    }

    /// Whether the storage or the code of an account changed.
    pub fn changes(&self, account: &Address) -> bool {
        let changes = self.changes.get(account);
        changes.is_some_and(|changes| changes.replaced || !changes.slots.is_empty())
    }

    /// What stands for all storage of an account, before the changes. Zero without an account.
    pub fn storage_root(&self, account: Address) -> Result<H256, QuoteError> {
        let state = self.state.account_state(account)?;
        Ok(state.map(|state| state.storage_root).unwrap_or_default())
    }

    /// Whether one of these slots changed, or an account itself where there is no slot. Those of one
    /// account have to come together.
    pub fn changes_any(&self, slots: &[(Address, Option<H256>)]) -> bool {
        slots.chunk_by(|a, b| a.0 == b.0).any(|slots| {
            let account = slots
                .first()
                .and_then(|(account, _)| self.changes.get(account));
            account.is_some_and(|account| {
                let changed = |(_, slot): &(_, Option<H256>)| match slot {
                    Some(slot) => account.slots.contains_key(slot),
                    None => account.account,
                };
                account.replaced || slots.iter().any(changed)
            })
        })
    }

    /// Whether one of these slots, which come by account, holds something else now.
    pub fn moves(&self, watched: &BTreeMap<(Address, H256), U256>) -> bool {
        let mut last: Option<(Address, Option<&Changes>)> = None;
        watched.iter().any(|((account, slot), value)| {
            let changes = match last {
                Some((same, changes)) if same == *account => changes,
                _ => self.changes.get(account),
            };
            last = Some((*account, changes));
            changes.is_some_and(|changes| {
                let now = changes.slots.get(slot);
                changes.replaced || now.is_some_and(|now| now != value)
            })
        })
    }
}

pub(crate) fn read(view: &View, address: Address, slot: H256) -> Result<U256, QuoteError> {
    let changes = view.changes.get(&address);
    if let Some(value) = changes.and_then(|changes| changes.slots.get(&slot)) {
        return Ok(*value);
    }
    Ok(view.state.storage_at(address, slot)?.unwrap_or_default())
}

pub(crate) fn low(value: U256, bits: usize) -> U256 {
    value & ((U256::one() << bits) - 1)
}

pub(crate) fn v2(view: &View, address: Address, exchange: Exchange) -> Result<V2Pool, QuoteError> {
    let word = read(view, address, index(RESERVES))?;
    let [reserve0, reserve1] = [word, word >> 112].map(|word| low(word, 112).low_u128());
    Ok(V2Pool {
        keep: exchange.keep(),
        ..V2Pool::new(reserve0, reserve1)
    })
}

/// Where a V3 or V4 pool keeps its state.
pub(crate) struct Place {
    address: Address,
    slot0: H256,
    liquidity: H256,
    ticks: H256,
    bitmap: H256,
    kind: Kind,
}

impl Place {
    /// The slot with the price.
    pub(crate) fn price(&self) -> H256 {
        self.slot0
    }

    pub(crate) fn new(address: Address, kind: Kind) -> Self {
        let (slot0, [liquidity, ticks, bitmap]) = match kind {
            // One contract holds every V4 pool, in a mapping from id to a struct.
            Kind::V4 { id, .. } => {
                let base = mapping(id, index(V4_POOLS));
                (base, [3, 4, 5].map(|n| after(base, n)))
            }
            Kind::V3 { exchange, .. } => {
                let [slot0, rest @ ..] = match exchange {
                    Exchange::Uniswap | Exchange::Sushi | Exchange::Lista | Exchange::Ring => {
                        V3_SLOTS
                    }
                    Exchange::Pancake => PANCAKE_SLOTS,
                    Exchange::Slipstream => SLIPSTREAM_SLOTS,
                }
                .map(index);
                (slot0, rest)
            }
            // These have no price of this sort.
            Kind::V2 { .. }
            | Kind::Curve { .. }
            | Kind::Fluid { .. }
            | Kind::Ekubo { .. }
            | Kind::Vault
            | Kind::CurveTried { .. }
            | Kind::Balancer
            | Kind::Maverick
            | Kind::Converter(_)
            | Kind::Maker => (index(0), [index(0); 3]),
        };
        Self {
            address,
            slot0,
            liquidity,
            ticks,
            bitmap,
            kind,
        }
    }
}

/// The slot `n` after another.
pub(crate) fn after(slot: H256, n: u64) -> H256 {
    let (next, _) = U256::from_big_endian(&slot.0).overflowing_add(n.into());
    H256(next.to_big_endian())
}

/// Price, tick, liquidity and fees: everything but the ticks.
pub(crate) struct Price {
    pub sqrt_price: ruint::aliases::U256,
    pub tick: i32,
    pub liquidity: u128,
    pub fees: Fees,
}

pub(crate) fn price(view: &View, at: &Place) -> Result<Price, QuoteError> {
    let slot0 = read(view, at.address, at.slot0)?;
    // An `int24`: move its sign bit to the top, then shift back.
    let tick = ((low(slot0 >> 160, 24).low_u32() << 8) as i32) >> 8;
    let fees = match at.kind {
        Kind::V2 { .. }
        | Kind::Curve { .. }
        | Kind::Fluid { .. }
        | Kind::Ekubo { .. }
        | Kind::Vault
        | Kind::CurveTried { .. }
        | Kind::Balancer
        | Kind::Maverick
        | Kind::Converter(_)
        | Kind::Maker => [3_000; 2],
        Kind::V3 { fee, .. } => [fee; 2],
        Kind::V4 { .. } => v4_fees(
            low(slot0 >> 208, 24).low_u32(),
            low(slot0 >> 184, 24).low_u32(),
        ),
    };
    Ok(Price {
        sqrt_price: ruint::aliases::U256::from_be_bytes(low(slot0, 160).to_big_endian()),
        tick,
        liquidity: low(read(view, at.address, at.liquidity)?, 128).low_u128(),
        fees,
    })
}

/// A V3 or V4 pool. Both swap by the same rules.
pub(crate) fn v3(view: &View, at: &Place) -> Result<V3Pool, QuoteError> {
    let (Kind::V3 { spacing, .. } | Kind::V4 { spacing, .. }) = at.kind else {
        return Err(QuoteError::Inconsistent(at.address));
    };
    let Price {
        sqrt_price,
        tick,
        liquidity,
        fees,
    } = price(view, at)?;
    let word_of = |tick: i32| tick.div_euclid(spacing).div_euclid(256);
    let first = word_of((tick - REACH).max(-MAX_TICK));
    let last = word_of((tick + REACH).min(MAX_TICK));
    let mut ticks = Vec::new();
    for word in first..=last {
        let bits = read(view, at.address, mapping(signed(word), at.bitmap))?;
        for bit in (0..256).filter(|bit| bits.bit(*bit as usize)) {
            let tick = (word * 256 + bit) * spacing;
            let info = read(view, at.address, mapping(signed(tick), at.ticks))?;
            // The bitmap marks only ticks that hold liquidity.
            if low(info, 128).is_zero() {
                return Err(QuoteError::Inconsistent(at.address));
            }
            ticks.push((tick, (info >> 128).low_u128() as i128));
        }
    }
    V3Pool::new(&V3State {
        sqrt_price,
        tick,
        liquidity,
        fees,
        ticks: Arc::new(Ticks {
            spacing,
            lo: (first * 256 * spacing).max(-MAX_TICK),
            hi: ((last * 256 + 255) * spacing).min(MAX_TICK),
            list: ticks,
        }),
    })
    .ok_or(QuoteError::Inconsistent(at.address))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_storage::{EngineType, Store};

    #[test]
    fn tells_what_changed() {
        let account = Address::from_low_u64_be;
        let store = Store::new("", EngineType::InMemory).unwrap();
        let state = store.state_view(*ethrex_common::constants::EMPTY_TRIE_HASH);
        let mut paid = AccountUpdate::new(account(1));
        paid.added_storage.insert(index(5), 7.into());
        let mut gone = AccountUpdate::new(account(2));
        gone.removed = true;
        // Only its balance changed.
        let mut richer = AccountUpdate::new(account(3));
        richer.info = Some(Default::default());
        let view = View::new(state.unwrap().unwrap(), &[paid, gone, richer]);

        let slots = |slots: &[(u64, u64)]| -> Vec<_> {
            let slot = |(a, s): &(u64, u64)| (account(*a), Some(index(*s)));
            slots.iter().map(slot).collect()
        };
        assert!(view.changes_any(&[(account(2), None)]));
        assert!(view.changes_any(&[(account(3), None)]));
        assert!(!view.changes_any(&[(account(1), None), (account(4), None)]));
        assert!([1, 2].iter().all(|a| view.changes(&account(*a))));
        assert!([3, 4].iter().all(|a| !view.changes(&account(*a))));
        assert!(view.changes_any(&slots(&[(0, 5), (1, 4), (1, 5), (3, 5)])));
        assert!(view.changes_any(&slots(&[(2, 1)])));
        assert!(!view.changes_any(&slots(&[(0, 5), (1, 4), (3, 5), (4, 1)])));

        let watched = |slots: &[(u64, u64, u64)]| -> BTreeMap<_, _> {
            let slot = |(a, s, v): &(u64, u64, u64)| ((account(*a), index(*s)), U256::from(*v));
            slots.iter().map(slot).collect()
        };
        assert!(view.moves(&watched(&[(0, 5, 1), (1, 4, 1), (1, 5, 6)])));
        assert!(view.moves(&watched(&[(2, 1, 0)])));
        // It holds that value already.
        assert!(!view.moves(&watched(&[(0, 5, 1), (1, 4, 1), (1, 5, 7), (3, 5, 1)])));
    }
}
