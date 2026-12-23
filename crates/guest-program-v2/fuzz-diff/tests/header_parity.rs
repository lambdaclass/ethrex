//! The header rules the node and the stateless guest each write out, on the same parents: the
//! child's gas limit, base fee and excess blob gas. A block one accepts and the other refuses
//! is a proof the chain cannot use, or one of a block it does not have.

#![cfg(not(target_os = "zkvm"))]

use ethrex_common::constants::DEFAULT_OMMERS_HASH;
use ethrex_common::types as node;
use ethrex_common::types::{
    BlockHeader, ChainConfig, ELASTICITY_MULTIPLIER, Fork, ForkBlobSchedule,
};
use evm::fork;
use primitives::U256;
use primitives::uint::Wide;
use ssz::PayloadFork;
use ssz::encode::{Input, Payload};
use stateless::header_validation as guest;

/// The highest gas limit a block can have.
const CEILING: u64 = (1 << 63) - 1;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Values around each of `centers`, and any others.
fn near(rng: &mut SplitMix64, centers: &[u64], spread: u64) -> u64 {
    match centers.get(rng.below(centers.len() as u64 + 1) as usize) {
        Some(center) => center
            .saturating_sub(spread / 2)
            .saturating_add(rng.below(spread)),
        None => rng.next() >> rng.below(64),
    }
}

#[test]
fn child_gas_limit_and_base_fee() {
    let mut rng = SplitMix64(1);
    let (mut valid, mut at_ceiling, mut refused_by_ceiling) = (0, 0, 0);
    for _ in 0..200_000 {
        let parent = near(
            &mut rng,
            &[1_024, 5_000, 30_000_000, CEILING, u64::MAX],
            200,
        );
        let delta = parent / 1_024;
        let bounds = [
            parent,
            parent - delta,
            parent.saturating_add(delta),
            CEILING,
        ];
        let child = near(&mut rng, &bounds, 6);
        let is_valid = node::check_gas_limit(child, parent);
        assert_eq!(
            guest::check_gas_limit(child, U256::from_u64(parent)),
            is_valid,
            "child {child}, parent {parent}"
        );
        valid += u32::from(is_valid);
        at_ceiling += u32::from(is_valid && child == CEILING);
        let is_near = parent.abs_diff(child) < delta;
        refused_by_ceiling += u32::from(is_near && child > CEILING && !is_valid);

        let gas_used = near(&mut rng, &[0, parent / 2, parent], 6).min(parent);
        let base_fee = near(&mut rng, &[0, 8, 1_000_000_000, u64::MAX], 20);
        let expected = node::calculate_base_fee_per_gas(
            child,
            parent,
            gas_used,
            base_fee,
            ELASTICITY_MULTIPLIER,
        );
        let found = guest::calculate_base_fee_per_gas(
            child,
            U256::from_u64(parent),
            U256::from_u64(gas_used),
            U256::from_u64(base_fee),
        );
        assert_eq!(
            found,
            expected.map(Wide::from_u64),
            "child {child}, parent {parent}, used {gas_used}, base fee {base_fee}"
        );
    }
    assert!(valid > 10_000 && at_ceiling > 100 && refused_by_ceiling > 100);
}

/// A child header's gas limit and base fee, and its parent's gas limit, gas used and base fee.
/// The payload holds the child's base fee in 256 bits.
#[derive(Clone, Copy, Debug)]
struct Child {
    gas_limit: u64,
    base_fee: U256,
    parent_gas_limit: u64,
    parent_gas_used: u64,
    parent_base_fee: u64,
}

impl Child {
    /// Whether the node takes the header: it has none with a base fee past 64 bits, and checks
    /// the others.
    fn node_accepts(&self) -> bool {
        let [base_fee, 0, 0, 0] = self.base_fee.0 else {
            return false;
        };
        let config = ChainConfig {
            london_block: Some(0),
            ..Default::default()
        };
        let parent = BlockHeader {
            number: 7,
            timestamp: 7,
            gas_limit: self.parent_gas_limit,
            gas_used: self.parent_gas_used,
            base_fee_per_gas: Some(self.parent_base_fee),
            ..Default::default()
        };
        let child = BlockHeader {
            number: 8,
            timestamp: 8,
            parent_hash: parent.hash(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            gas_limit: self.gas_limit,
            base_fee_per_gas: Some(base_fee),
            ..Default::default()
        };
        node::validate_block_header(&child, &parent, &config, ELASTICITY_MULTIPLIER).is_ok()
    }

    /// Whether the guest takes the header, of a payload decoded from its input.
    fn guest_accepts(&self) -> bool {
        let mut input = Input::empty(PayloadFork::Gloas);
        let limbs = self.base_fee.0.map(u64::to_le_bytes);
        input.payload = Payload {
            block_number: 8,
            timestamp: 8,
            gas_limit: self.gas_limit,
            base_fee_per_gas: limbs.as_flattened().try_into().unwrap(),
            ..Default::default()
        };
        let body = input.body();
        let input = ssz::decode_stateless_input(&body).unwrap();
        let parent = guest::Parent {
            number: U256::from_u64(7),
            gas_limit: U256::from_u64(self.parent_gas_limit),
            gas_used: U256::from_u64(self.parent_gas_used),
            timestamp: U256::from_u64(7),
            base_fee_per_gas: U256::from_u64(self.parent_base_fee),
            blob_gas_used: 0,
            excess_blob_gas: 0,
        };
        let payload = &input.new_payload_request.execution_payload;
        guest::validate_header::<fork::Amsterdam>(&parent, payload)
    }
}

/// The spec's base fee of a child, on a gas target the node accepts: up to 9/8 of a 64-bit
/// base fee, or more for a parent past its gas limit.
fn spec_base_fee(parent_gas_limit: u64, parent_gas_used: u64, parent_base_fee: u64) -> u128 {
    let (target, base_fee) = (parent_gas_limit / 2, u128::from(parent_base_fee));
    let delta = base_fee * u128::from(parent_gas_used.abs_diff(target)) / u128::from(target) / 8;
    match parent_gas_used.cmp(&target) {
        std::cmp::Ordering::Equal => base_fee,
        std::cmp::Ordering::Greater => base_fee + delta.max(1),
        std::cmp::Ordering::Less => base_fee - delta,
    }
}

/// The node and the guest accept the same headers, on every base fee a payload can hold: the
/// spec's, if it is at most 2^64 - 1, and no other. Past that the node's headers cannot hold
/// it, and the guest refuses it.
#[test]
fn child_header_acceptance() {
    let mut rng = SplitMix64(2);
    let (mut accepted, mut at_ceiling, mut past_ceiling) = (0, 0, 0);
    for _ in 0..50_000 {
        let parent_gas_limit = near(&mut rng, &[5_000, 30_000_000, CEILING], 200).max(5_000);
        let gas_limit = match rng.below(8) {
            0 => parent_gas_limit.saturating_add(parent_gas_limit / 1_024),
            _ => parent_gas_limit.min(CEILING),
        };
        let gas_used = [0, parent_gas_limit / 2, parent_gas_limit];
        let parent_gas_used = near(&mut rng, &gas_used, 6).min(parent_gas_limit);
        // The highest base fee whose child, on a full block, has one of 64 bits: 2^64 - 1.
        let highest_on_full = 16_397_105_843_297_379_214;
        let base_fees = [0, 8, 1_000_000_000, highest_on_full, u64::MAX];
        let parent_base_fee = near(&mut rng, &base_fees, 4);

        let spec = spec_base_fee(parent_gas_limit, parent_gas_used, parent_base_fee);
        let candidates = [
            spec,
            spec.saturating_sub(1),
            spec + 1,
            u128::from(u64::MAX),
            spec % (1 << 64),
        ];
        for candidate in candidates {
            let child = Child {
                gas_limit,
                base_fee: U256([candidate as u64, (candidate >> 64) as u64, 0, 0]),
                parent_gas_limit,
                parent_gas_used,
                parent_base_fee,
            };
            let accepts = child.node_accepts();
            assert_eq!(child.guest_accepts(), accepts, "{child:?}");
            if node::check_gas_limit(gas_limit, parent_gas_limit) {
                let is_valid = candidate == spec && spec <= u128::from(u64::MAX);
                assert_eq!(accepts, is_valid, "{child:?}");
            }
            accepted += u32::from(accepts);
            at_ceiling += u32::from(accepts && candidate == u128::from(u64::MAX));
            past_ceiling += u32::from(candidate > u128::from(u64::MAX));
        }
    }
    assert!(accepted > 10_000 && at_ceiling > 100 && past_ceiling > 1_000);
}

fn excess_blob_gas<F: fork::Fork>(node_fork: Fork, base_fee_update_fraction: u64) {
    let schedule = ForkBlobSchedule {
        base_fee_update_fraction,
        max: F::BLOB_SCHEDULE_MAX as u32,
        target: F::BLOB_SCHEDULE_TARGET as u32,
    };
    let mut rng = SplitMix64(base_fee_update_fraction);
    let target = F::BLOB_SCHEDULE_TARGET * F::GAS_PER_BLOB;
    let (mut none, mut zero, mut some) = (0, 0, 0);
    for _ in 0..5_000 {
        // From no excess to one whose blob base fee is past 256 bits, and to 64 bits.
        let excess = near(
            &mut rng,
            &[0, target, 100_000_000, 2_040_997_584, u64::MAX],
            1 << 20,
        );
        let blobs = rng.below(F::BLOB_SCHEDULE_MAX + 1);
        let used = match rng.below(10) {
            0 => rng.next(),
            _ => blobs * F::GAS_PER_BLOB,
        };
        let base_fee = near(&mut rng, &[0, 16, 1_000_000_000, u64::MAX], 10);
        let parent = BlockHeader {
            excess_blob_gas: Some(excess),
            blob_gas_used: Some(used),
            base_fee_per_gas: Some(base_fee),
            ..Default::default()
        };
        let expected = node::calc_excess_blob_gas(&parent, schedule, node_fork);
        let parent = guest::Parent {
            number: U256::ONE,
            gas_limit: U256::from_u64(30_000_000),
            gas_used: U256::ZERO,
            timestamp: U256::ONE,
            base_fee_per_gas: U256::from_u64(base_fee),
            blob_gas_used: used,
            excess_blob_gas: excess,
        };
        assert_eq!(
            guest::calculate_excess_blob_gas::<F>(&parent),
            expected,
            "excess {excess}, used {used}, base fee {base_fee} at {node_fork:?}"
        );
        match expected {
            None => none += 1,
            Some(0) => zero += 1,
            Some(_) => some += 1,
        }
    }
    assert!(none > 100 && zero > 100 && some > 1_000);
}

#[test]
fn child_excess_blob_gas() {
    excess_blob_gas::<fork::Osaka>(Fork::Osaka, 5_007_716);
    excess_blob_gas::<fork::Amsterdam>(Fork::Amsterdam, 11_684_671);
}
