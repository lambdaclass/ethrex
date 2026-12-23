//! The header rules the node and the stateless guest each write out, on the same parents: the
//! child's gas limit, base fee and excess blob gas. A block one accepts and the other refuses
//! is a proof the chain cannot use, or one of a block it does not have.

#![cfg(not(target_os = "zkvm"))]

use ethrex_common::types as node;
use ethrex_common::types::{BlockHeader, ELASTICITY_MULTIPLIER, Fork, ForkBlobSchedule};
use evm::fork;
use primitives::U256;
use primitives::uint::Wide;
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
        // The guest's fee is wider than the node's 64 bits, where the node gives none.
        let found = guest::calculate_base_fee_per_gas(
            child,
            U256::from_u64(parent),
            U256::from_u64(gas_used),
            U256::from_u64(base_fee),
        )
        .filter(|fee| *fee <= Wide::from_u64(u64::MAX));
        assert_eq!(
            found,
            expected.map(Wide::from_u64),
            "child {child}, parent {parent}, used {gas_used}, base fee {base_fee}"
        );
    }
    assert!(valid > 10_000 && at_ceiling > 100 && refused_by_ceiling > 100);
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
