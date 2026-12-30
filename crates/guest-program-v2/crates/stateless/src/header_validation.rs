//! The payload's header against its parent, the last witness header (`fork.py:validate_header`,
//! `calculate_base_fee_per_gas`, `check_gas_limit`; `vm/gas.py:calculate_excess_blob_gas`).
//! Amsterdam's and BPO2's are the same code with the same blob schedule
//! (`bpo2/fork.py:validate_header`); the fork supplies the schedule, which Osaka's blockchain
//! tests change.
//!
//! The parent's `Uint` fields are converted to 256 bits before use; one that needs more makes
//! the payload invalid, a deliberate divergence from the spec's unbounded integers: only a
//! prover-chosen parent can hold such a field. Within 256 bits every formula is computed
//! exactly, in 512 bits where the spec's unbounded intermediates need them.
//!
//! `check_gas_limit` also refuses a gas limit past `MAX_GAS_LIMIT`, 2^63 - 1, which the spec
//! does not bound: a deliberate divergence that keeps this validator in agreement with the
//! node's (`crates/common/types/block.rs`), whose gas limits fit a signed 64-bit integer.
//!
//! `calculate_base_fee_per_gas` also refuses a base fee past `MAX_BASE_FEE_PER_GAS`, 2^64 - 1,
//! the parent's or the child's, which the spec does not bound either: the node's headers hold
//! the base fee in 64 bits, so it has no block with a higher one, and no child of one.

use evm::fork::Fork;
use primitives::U256;
use ssz::ExecutionPayload;

pub use evm::gas::blob_gas_price_up_to;

use crate::header::Header;
use crate::uint::Wide;

const ELASTICITY_MULTIPLIER: u64 = 2;
const BASE_FEE_MAX_CHANGE_DENOMINATOR: u64 = 8;
const LIMIT_ADJUSTMENT_FACTOR: u64 = 1024;
const LIMIT_MINIMUM: u64 = 5000;
/// The highest gas limit the node allows a block: 2^63 - 1.
const MAX_GAS_LIMIT: u64 = (1 << 63) - 1;
/// The highest base fee a header of the node can have.
const MAX_BASE_FEE_PER_GAS: u64 = u64::MAX;
const MAX_EXTRA_DATA_BYTES: usize = 32;

const BLOB_BASE_COST: u64 = 1 << 13;

/// The parent's fields `validate_header` reads, in 256 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parent {
    pub number: U256,
    pub gas_limit: U256,
    pub gas_used: U256,
    pub timestamp: U256,
    pub base_fee_per_gas: U256,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
}

impl Parent {
    /// `None` when a field needs more than 256 bits (a deliberate divergence).
    pub fn of(header: &Header<'_>) -> Option<Self> {
        crypto::profile_scope!(HeaderValidation);
        Some(Self {
            number: header.number.to_u256()?,
            gas_limit: header.gas_limit.to_u256()?,
            gas_used: header.gas_used.to_u256()?,
            timestamp: header.timestamp,
            base_fee_per_gas: header.base_fee_per_gas.to_u256()?,
            blob_gas_used: header.blob_gas_used,
            excess_blob_gas: header.excess_blob_gas,
        })
    }
}

/// Every check of `validate_header` except the last, the parent-hash link, which the caller
/// makes against the hash of the parent's raw bytes. The difficulty, nonce and ommers hash
/// of a header rebuilt from a payload are the constants these checks want, so they are not
/// repeated.
pub fn validate_header<F: Fork>(parent: &Parent, payload: &ExecutionPayload<'_>) -> bool {
    crypto::profile_scope!(HeaderValidation);
    if payload.block_number < 1 {
        return false;
    }
    if calculate_excess_blob_gas::<F>(parent) != Some(payload.excess_blob_gas) {
        return false;
    }
    if payload.gas_used > payload.gas_limit {
        return false;
    }
    let expected_base_fee = calculate_base_fee_per_gas(
        payload.gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas,
    );
    if expected_base_fee != Some(Wide::from_u256(payload.base_fee_per_gas)) {
        return false;
    }
    if U256::from_u64(payload.timestamp) <= parent.timestamp {
        return false;
    }
    if parent.number.checked_add(U256::ONE) != Some(U256::from_u64(payload.block_number)) {
        return false;
    }
    payload.extra_data.len() <= MAX_EXTRA_DATA_BYTES
}

/// `check_gas_limit(gas_limit, parent_gas_limit)`, and a gas limit of at most `MAX_GAS_LIMIT`.
pub fn check_gas_limit(gas_limit: u64, parent_gas_limit: U256) -> bool {
    if gas_limit > MAX_GAS_LIMIT {
        return false;
    }
    let gas_limit = U256::from_u64(gas_limit);
    let max_adjustment_delta = parent_gas_limit
        .div_rem(U256::from_u64(LIMIT_ADJUSTMENT_FACTOR))
        .0;
    // An upper bound past 2^256 is above every gas limit, so only a bound that fits can fail.
    if let Some(upper) = parent_gas_limit.checked_add(max_adjustment_delta)
        && gas_limit >= upper
    {
        return false;
    }
    let lower = parent_gas_limit.wrapping_sub(max_adjustment_delta);
    gas_limit > lower && gas_limit >= U256::from_u64(LIMIT_MINIMUM)
}

/// `calculate_base_fee_per_gas`, or `None` where the spec raises (a gas limit out of
/// bounds) or the parent's base fee or the result is past `MAX_BASE_FEE_PER_GAS`.
pub fn calculate_base_fee_per_gas(
    gas_limit: u64,
    parent_gas_limit: U256,
    parent_gas_used: U256,
    parent_base_fee_per_gas: U256,
) -> Option<Wide> {
    let parent_gas_target = parent_gas_limit
        .div_rem(U256::from_u64(ELASTICITY_MULTIPLIER))
        .0;
    if !check_gas_limit(gas_limit, parent_gas_limit) {
        return None;
    }
    if parent_base_fee_per_gas > U256::from_u64(MAX_BASE_FEE_PER_GAS) {
        return None;
    }
    let base_fee = Wide::from_u256(parent_base_fee_per_gas);
    if parent_gas_used == parent_gas_target {
        return Some(base_fee);
    }
    let increase = parent_gas_used > parent_gas_target;
    let gas_used_delta = if increase {
        parent_gas_used.wrapping_sub(parent_gas_target)
    } else {
        parent_gas_target.wrapping_sub(parent_gas_used)
    };
    // floor(floor(x / target) / 8): a passing gas-limit check means a target of at least 512.
    let base_fee_per_gas_delta = Wide::product(parent_base_fee_per_gas, gas_used_delta)
        .checked_div(parent_gas_target)?
        .checked_div_u64(BASE_FEE_MAX_CHANGE_DENOMINATOR)?;
    if increase {
        base_fee
            .checked_add(base_fee_per_gas_delta.max(Wide::from_u64(1)))
            .filter(|fee| *fee <= Wide::from_u64(MAX_BASE_FEE_PER_GAS))
    } else {
        // The delta is at most an eighth of the base fee.
        base_fee.checked_sub(base_fee_per_gas_delta)
    }
}

/// `calculate_excess_blob_gas(parent)`, or `None` where its `U64` arithmetic overflows and the
/// spec raises.
pub fn calculate_excess_blob_gas<F: Fork>(parent: &Parent) -> Option<u64> {
    let excess_blob_gas = parent.excess_blob_gas;
    let blob_gas_used = parent.blob_gas_used;
    let parent_blob_gas = excess_blob_gas.checked_add(blob_gas_used)?;
    let target_blob_gas_per_block = F::GAS_PER_BLOB * F::BLOB_SCHEDULE_TARGET;
    if parent_blob_gas < target_blob_gas_per_block {
        return Some(0);
    }
    // base_blob_tx_price > target_blob_gas_price, that is
    // BLOB_BASE_COST * base_fee > GAS_PER_BLOB * blob_gas_price(excess).
    let base_blob_tx_price =
        Wide::from_u256(parent.base_fee_per_gas).checked_mul_u64(BLOB_BASE_COST)?;
    let reserve_price_applies = match blob_gas_price_up_to::<F>(excess_blob_gas, MAX_BLOB_GAS_PRICE)
    {
        Some(price) => Wide::from_u256(price)
            .checked_mul_u64(F::GAS_PER_BLOB)
            .is_some_and(|target_blob_gas_price| base_blob_tx_price > target_blob_gas_price),
        // A price past the bound makes the target price at least 2^273, above any 256-bit
        // base fee times BLOB_BASE_COST.
        None => false,
    };
    if reserve_price_applies {
        let delta = F::BLOB_SCHEDULE_MAX - F::BLOB_SCHEDULE_TARGET;
        let scaled = blob_gas_used.checked_mul(delta)? / F::BLOB_SCHEDULE_MAX;
        return excess_blob_gas.checked_add(scaled);
    }
    Some(parent_blob_gas - target_blob_gas_per_block)
}

/// The largest blob gas price worth computing: past it, `GAS_PER_BLOB` times the price is
/// above `BLOB_BASE_COST` times any 256-bit base fee, so the reserve price never applies.
const MAX_BLOB_GAS_PRICE: U256 = U256::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use evm::fork::{Bpo2, Osaka};

    fn parent(excess_blob_gas: u64, blob_gas_used: u64, base_fee: u64) -> Parent {
        Parent {
            number: U256::ONE,
            gas_limit: U256::from_u64(30_000_000),
            gas_used: U256::ZERO,
            timestamp: U256::ONE,
            base_fee_per_gas: U256::from_u64(base_fee),
            blob_gas_used,
            excess_blob_gas,
        }
    }

    /// `osaka/vm/gas.py:calculate_excess_blob_gas`, computed with execution-specs: Osaka's target
    /// of 6 blobs, its maximum of 9 and its update fraction 5,007,716, where BPO2's schedule gives
    /// other values.
    #[test]
    fn the_excess_blob_gas_follows_the_forks_schedule() {
        for (excess, used, base_fee, osaka) in [
            (0, 6 << 17, 7, 0),
            (1 << 20, 3 << 17, 1, 655_360),
            (10_000_000, 9 << 17, 1_000_000_000_000, 10_393_216),
        ] {
            let parent = parent(excess, used, base_fee);
            assert_eq!(calculate_excess_blob_gas::<Osaka>(&parent), Some(osaka));
        }
        // Under BPO2's target of 14 blobs, 9 used blobs and the excess above leave none.
        assert_eq!(
            calculate_excess_blob_gas::<Bpo2>(&parent(0, 9 << 17, 7)),
            Some(0)
        );
        assert_eq!(
            calculate_excess_blob_gas::<Osaka>(&parent(0, 9 << 17, 7)),
            Some(3 << 17)
        );
    }

    /// The node's gas limit bounds, `check_gas_limit` in `crates/common/types/block.rs`, on the
    /// same pairs as its test: never past 2^63 - 1, and where the parent's gas limit plus or
    /// minus its delta is out of range.
    #[test]
    fn gas_limit_bounds_match_the_node() {
        let max = MAX_GAS_LIMIT;
        let max_delta = max / LIMIT_ADJUSTMENT_FACTOR;
        // The highest parent with a valid child: `highest - (highest / 1024 - 1)` is `max`.
        let highest = 9_232_388_040_800_870_406;
        for (gas_limit, parent_gas_limit, valid) in [
            (max, max, true),
            (max - max_delta + 1, max, true),
            (max - max_delta, max, false),
            (max, max - 1, true),
            (max + 1, max, false),
            (u64::MAX, max, false),
            (u64::MAX, u64::MAX, false),
            (max, highest, true),
            (max - 1, highest, false),
            (max, highest + 1, false),
            (max, u64::MAX, false),
            (0, max, false),
            (max, 0, false),
            (0, 0, false),
            (1_023, 1_023, false),
            (5_000, 1_023, false),
            (5_000, 4_996, false),
            (5_000, 4_997, true),
            (4_999, 5_000, false),
            (5_000, 5_000, true),
        ] {
            assert_eq!(
                check_gas_limit(gas_limit, U256::from_u64(parent_gas_limit)),
                valid,
                "limit {gas_limit}, parent {parent_gas_limit}"
            );
        }
        // A parent past 64 bits has no child with a 64-bit gas limit.
        assert!(!check_gas_limit(max, U256::MAX));
    }
}
