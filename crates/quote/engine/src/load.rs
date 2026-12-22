//! Reads Uniswap pool state straight from contract storage.

use crate::QuoteError;
use ethrex_common::{Address, H256, U256, utils::keccak};
use ethrex_quote::{V2Pool, V3Pool, v3::V3State};
use ethrex_storage::StateView;

const MAX_TICK: i32 = 887_272;
/// Ticks loaded on each side of the price, rounded out to whole bitmap words. 5000 ticks is a
/// price change of about 65%.
const REACH: i32 = 5_000;

/// Storage slots of the V3 pool contract.
const SLOT0: u64 = 0;
const LIQUIDITY: u64 = 4;
const TICKS: u64 = 5;
const TICK_BITMAP: u64 = 6;
/// Storage slot of the V2 pair holding both reserves.
const RESERVES: u64 = 8;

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

pub(crate) fn read(view: &StateView, address: Address, slot: H256) -> Result<U256, QuoteError> {
    Ok(view.storage_at(address, slot)?.unwrap_or_default())
}

fn low(value: U256, bits: usize) -> U256 {
    value & ((U256::one() << bits) - 1)
}

pub(crate) fn v2(view: &StateView, address: Address) -> Result<V2Pool, QuoteError> {
    let word = read(view, address, index(RESERVES))?;
    Ok(V2Pool {
        reserve0: low(word, 112).low_u128(),
        reserve1: low(word >> 112, 112).low_u128(),
    })
}

/// Price, tick and liquidity: everything a swap changes.
pub(crate) struct Price {
    pub sqrt_price: ruint::aliases::U256,
    pub tick: i32,
    pub liquidity: u128,
}

pub(crate) fn price(view: &StateView, address: Address) -> Result<Price, QuoteError> {
    let slot0 = read(view, address, index(SLOT0))?;
    // An `int24`: move its sign bit to the top, then shift back.
    let tick = ((low(slot0 >> 160, 24).low_u32() << 8) as i32) >> 8;
    Ok(Price {
        sqrt_price: ruint::aliases::U256::from_be_bytes(low(slot0, 160).to_big_endian()),
        tick,
        liquidity: low(read(view, address, index(LIQUIDITY))?, 128).low_u128(),
    })
}

pub(crate) fn v3(
    view: &StateView,
    address: Address,
    fee: u32,
    spacing: i32,
) -> Result<V3Pool, QuoteError> {
    let Price {
        sqrt_price,
        tick,
        liquidity,
    } = price(view, address)?;
    let word_of = |tick: i32| tick.div_euclid(spacing).div_euclid(256);
    let first = word_of((tick - REACH).max(-MAX_TICK));
    let last = word_of((tick + REACH).min(MAX_TICK));
    let mut ticks = Vec::new();
    for word in first..=last {
        let bits = read(view, address, mapping(signed(word), index(TICK_BITMAP)))?;
        for bit in (0..256).filter(|bit| bits.bit(*bit as usize)) {
            let tick = (word * 256 + bit) * spacing;
            let info = read(view, address, mapping(signed(tick), index(TICKS)))?;
            // The bitmap marks only ticks that hold liquidity.
            if low(info, 128).is_zero() {
                return Err(QuoteError::Inconsistent(address));
            }
            ticks.push((tick, (info >> 128).low_u128() as i128));
        }
    }
    V3Pool::new(&V3State {
        sqrt_price,
        tick,
        liquidity,
        fee,
        spacing,
        tick_lo: (first * 256 * spacing).max(-MAX_TICK),
        tick_hi: ((last * 256 + 255) * spacing).min(MAX_TICK),
        ticks,
    })
    .ok_or(QuoteError::Inconsistent(address))
}
