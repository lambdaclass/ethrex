//! Reads the state of Uniswap pools and their relatives straight from contract storage.

use crate::{Exchange, Kind, QuoteError};
use ethrex_common::{Address, H256, U256, types::AccountUpdate, utils::keccak};
use ethrex_quote::{
    V2Pool, V3Pool,
    v3::{Fees, Ticks, V3State, v4_fees},
};
use ethrex_storage::StateView;
use std::{collections::HashMap, sync::Arc};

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
    changes: HashMap<(Address, H256), U256>,
}

impl View {
    pub fn new(state: StateView, changes: &[AccountUpdate]) -> Self {
        let changes = changes.iter().flat_map(|account| {
            let slots = account.added_storage.iter();
            slots.map(|(slot, value)| ((account.address, *slot), *value))
        });
        Self {
            state,
            changes: changes.collect(),
        }
    }
}

pub(crate) fn read(view: &View, address: Address, slot: H256) -> Result<U256, QuoteError> {
    if let Some(value) = view.changes.get(&(address, slot)) {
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
