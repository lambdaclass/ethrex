//! The excess blob gas of blocks around the activation of a blob schedule (EIP-7892).
//!
//! A block takes the schedule in force at its own timestamp, not at its parent's: both the
//! target and the EIP-7918 reserve price comparison follow it. Each vector below changes its
//! result with the schedule, so using the parent's schedule, or the wrong side of the
//! activation timestamp, fails.

use ethrex_common::{
    H256, U256,
    types::{
        BlobSchedule, BlockHeader, ChainConfig, ForkBlobSchedule, InvalidBlockHeaderError,
        calc_excess_blob_gas, validate_prague_header_fields,
    },
};

const OSAKA: ForkBlobSchedule = ForkBlobSchedule {
    target: 6,
    max: 9,
    base_fee_update_fraction: 5_007_716,
};
const BPO1: ForkBlobSchedule = ForkBlobSchedule {
    target: 10,
    max: 15,
    base_fee_update_fraction: 8_346_193,
};
const BPO2: ForkBlobSchedule = ForkBlobSchedule {
    target: 14,
    max: 21,
    base_fee_update_fraction: 11_684_671,
};

/// The timestamp from which the second schedule of a transition applies.
const ACTIVATION: u64 = 15_000;

struct Vector {
    parent_excess_blob_gas: u64,
    parent_blob_gas_used: u64,
    parent_base_fee_per_gas: u64,
    /// The excess blob gas of a child before the activation, and from it on.
    before: u64,
    after: u64,
}

/// A chain with Osaka from genesis, whose later schedules activate at the given timestamps.
fn config(bpo1_time: Option<u64>, bpo2_time: Option<u64>) -> ChainConfig {
    ChainConfig {
        london_block: Some(0),
        terminal_total_difficulty: Some(U256::zero()),
        terminal_total_difficulty_passed: true,
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        bpo1_time,
        bpo2_time,
        blob_schedule: BlobSchedule::default(),
        ..Default::default()
    }
}

/// The header of a child, with the fields that its fork requires, Prague or later.
fn child(config: &ChainConfig, timestamp: u64, excess_blob_gas: u64) -> BlockHeader {
    let is_amsterdam = config.is_amsterdam_activated(timestamp);
    BlockHeader {
        number: 2,
        timestamp,
        blob_gas_used: Some(0),
        excess_blob_gas: Some(excess_blob_gas),
        parent_beacon_block_root: Some(H256::zero()),
        requests_hash: Some(H256::zero()),
        block_access_list_hash: is_amsterdam.then(H256::zero),
        slot_number: is_amsterdam.then_some(2),
        ..Default::default()
    }
}

/// Checks the vectors on each side of the activation: in the schedule the config resolves, in
/// the excess blob gas it gives, and in the validation of a header that carries it.
fn check(
    config: ChainConfig,
    before: ForkBlobSchedule,
    after: ForkBlobSchedule,
    vectors: &[Vector],
) {
    // Parent and child timestamps, whose child is before, at and after the activation.
    for (parent_timestamp, timestamp, activated) in [
        (14_987, 14_999, false),
        (14_988, ACTIVATION, true),
        (14_999, 15_011, true),
        (15_011, 15_023, true),
    ] {
        let expected_schedule = if activated { after } else { before };
        let schedule = config
            .get_fork_blob_schedule(timestamp)
            .expect("a schedule is in force");
        assert_eq!(schedule, expected_schedule, "at {timestamp}");

        for vector in vectors {
            let parent = BlockHeader {
                number: 1,
                timestamp: parent_timestamp,
                base_fee_per_gas: Some(vector.parent_base_fee_per_gas),
                blob_gas_used: Some(vector.parent_blob_gas_used),
                excess_blob_gas: Some(vector.parent_excess_blob_gas),
                ..Default::default()
            };
            let (expected, other) = if activated {
                (vector.after, vector.before)
            } else {
                (vector.before, vector.after)
            };
            assert_ne!(expected, other, "a vector must tell the schedules apart");

            let excess = calc_excess_blob_gas(&parent, schedule, config.fork(timestamp));
            assert_eq!(excess, Some(expected), "at {timestamp}");

            validate_prague_header_fields(&child(&config, timestamp, expected), &parent, &config)
                .expect("the header has the right excess blob gas");
            assert!(
                matches!(
                    validate_prague_header_fields(
                        &child(&config, timestamp, other),
                        &parent,
                        &config
                    ),
                    Err(InvalidBlockHeaderError::ExcessBlobGasIncorrect)
                ),
                "at {timestamp}: the excess blob gas of the other schedule is rejected"
            );
        }
    }
}

#[test]
fn osaka_to_bpo1() {
    check(
        config(Some(ACTIVATION), None),
        OSAKA,
        BPO1,
        &[
            // Under the reserve price from the activation on.
            Vector {
                parent_excess_blob_gas: 3_670_016,
                parent_blob_gas_used: 786_432,
                parent_base_fee_per_gas: 17,
                before: 3_670_016,
                after: 3_932_160,
            },
            // At the reserve price, which is not under it.
            Vector {
                parent_excess_blob_gas: 5_505_024,
                parent_blob_gas_used: 1_179_648,
                parent_base_fee_per_gas: 16,
                before: 5_898_240,
                after: 5_373_952,
            },
        ],
    );
}

/// Vectors of a change from the schedule of BPO1 to that of BPO2.
const BPO1_TO_BPO2: [Vector; 2] = [
    // Under the reserve price from the activation on.
    Vector {
        parent_excess_blob_gas: 6_116_684,
        parent_blob_gas_used: 1_310_720,
        parent_base_fee_per_gas: 17,
        before: 6_116_684,
        after: 6_553_590,
    },
    // At the reserve price, which is not under it.
    Vector {
        parent_excess_blob_gas: 9_175_040,
        parent_blob_gas_used: 1_966_080,
        parent_base_fee_per_gas: 32,
        before: 9_830_400,
        after: 9_306_112,
    },
];

#[test]
fn bpo1_to_bpo2() {
    check(config(Some(0), Some(ACTIVATION)), BPO1, BPO2, &BPO1_TO_BPO2);
}

/// Amsterdam and Hegota with entries of their own, as a genesis may pin them.
#[test]
fn amsterdam_to_hegota() {
    let mut config = ChainConfig {
        amsterdam_time: Some(0),
        hegota_time: Some(ACTIVATION),
        ..config(Some(0), Some(0))
    };
    config.blob_schedule.amsterdam = Some(BPO1);
    config.blob_schedule.hegota = Some(BPO2);
    check(config, BPO1, BPO2, &BPO1_TO_BPO2);
}
