//! Header validation against the parent (`fork.py:validate_header`). Expected values are the
//! spec's: `fork.calculate_base_fee_per_gas`, `fork.check_gas_limit` and
//! `vm.gas.calculate_excess_blob_gas` / `calculate_blob_gas_price` at tests-zkevm@v21.0.1,
//! computed with execution-specs on the operands listed.

mod common;

use common::*;
use evm::fork::Amsterdam;
use primitives::U256;
use stateless::Stage;
use stateless::header_validation::{
    Parent, blob_gas_price_up_to, calculate_base_fee_per_gas, calculate_excess_blob_gas,
    check_gas_limit,
};
use stateless::uint::Wide;

fn hex_u256(text: &str) -> U256 {
    let digits = primitives::hex::decode(&format!("{text:0>64}")).unwrap();
    U256::from_be_slice(&digits).unwrap()
}

/// A value of up to 512 bits from hex, compared through its quotient and remainder by 2^256.
fn hex_wide(text: &str) -> Wide {
    let padded = format!("{text:0>128}");
    let high = Wide::from_u256(hex_u256(&padded[..64]));
    let low = Wide::from_u256(hex_u256(&padded[64..]));
    let mut shifted = high;
    for _ in 0..4 {
        shifted = shifted.checked_mul_u64(1 << 32).unwrap();
        shifted = shifted.checked_mul_u64(1 << 32).unwrap();
    }
    shifted.checked_add(low).unwrap()
}

const TWO_255: &str = "8000000000000000000000000000000000000000000000000000000000000000";

#[test]
fn base_fee_matches_the_spec() {
    let u = U256::from_u64;
    let cases: [(u64, U256, U256, U256, &str); 6] = [
        (30_000_000, u(30_000_000), u(15_000_000), u(7), "7"),
        (
            30_000_000,
            u(30_000_000),
            u(30_000_000),
            u(1_000_000_000),
            "430e2340",
        ),
        (
            30_000_000,
            u(30_000_000),
            u(0),
            u(1_000_000_000),
            "342770c0",
        ),
        // Below target: max(delta, 1) lifts a zero base fee to 1.
        (30_000_000, u(30_000_000), u(20_000_000), u(0), "1"),
        // The highest base fee: 2^64 - 1.
        (
            30_000_000,
            u(30_000_000),
            u(15_000_000),
            u(u64::MAX),
            "ffffffffffffffff",
        ),
        (
            30_000_000,
            u(30_000_000),
            u(30_000_000),
            u(16_397_105_843_297_379_214),
            "ffffffffffffffff",
        ),
    ];
    for (gas_limit, parent_gas_limit, parent_gas_used, parent_base_fee, expected) in cases {
        assert_eq!(
            calculate_base_fee_per_gas(
                gas_limit,
                parent_gas_limit,
                parent_gas_used,
                parent_base_fee
            ),
            Some(hex_wide(expected)),
            "{gas_limit} {parent_gas_limit:?} {parent_gas_used:?} {parent_base_fee:?}"
        );
    }
    // A gas limit at the upper bound raises in the spec.
    assert_eq!(
        calculate_base_fee_per_gas(30_029_296, u(30_000_000), u(0), u(7)),
        None
    );
    // Past 2^64 - 1, which no header of the node can hold: the child's base fee by the spec's
    // formula, and then the parent's.
    let two_64 = hex_u256("10000000000000000");
    for (parent_gas_used, parent_base_fee) in [
        (u(15_000_001), u(u64::MAX)),
        (u(30_000_000), u(16_397_105_843_297_379_215)),
        (U256::MAX, u(1_000_000_000)),
        (u(15_000_000), two_64),
        (u(0), two_64),
        (u(0), U256::MAX),
    ] {
        assert_eq!(
            calculate_base_fee_per_gas(30_000_000, u(30_000_000), parent_gas_used, parent_base_fee),
            None,
            "{parent_gas_used:?} {parent_base_fee:?}"
        );
    }
    // A gas limit past 2^63 - 1, which `check_gas_limit` refuses, as the node does.
    assert_eq!(
        calculate_base_fee_per_gas(u64::MAX, two_64, two_64, u(7)),
        None
    );
}

#[test]
fn gas_limit_bounds_match_the_spec() {
    let u = U256::from_u64;
    let cases = [
        (30_029_296, u(30_000_000), false),
        (30_029_295, u(30_000_000), true),
        (29_970_704, u(30_000_000), false),
        (29_970_705, u(30_000_000), true),
        (4999, u(5000), false),
        (5000, u(5001), true),
        (1022, u(1023), false),
        (1023, u(1023), false),
        (u64::MAX, U256::MAX, false),
    ];
    for (gas_limit, parent_gas_limit, expected) in cases {
        assert_eq!(
            check_gas_limit(gas_limit, parent_gas_limit),
            expected,
            "{gas_limit}"
        );
    }
}

fn parent(excess_blob_gas: u64, blob_gas_used: u64, base_fee_per_gas: U256) -> Parent {
    Parent {
        number: U256::from_u64(1),
        gas_limit: U256::from_u64(30_000_000),
        gas_used: U256::ZERO,
        timestamp: U256::ONE,
        base_fee_per_gas,
        blob_gas_used,
        excess_blob_gas,
    }
}

#[test]
fn excess_blob_gas_matches_the_spec() {
    const TARGET: u64 = 14 << 17;
    let u = U256::from_u64;
    let two_200 = hex_u256(&format!("1{}", "0".repeat(50)));
    let cases: [(u64, u64, U256, Option<u64>); 11] = [
        (0, 0, u(7), Some(0)),
        (TARGET, 0, u(7), Some(0)),
        (TARGET - 1, 0, two_200, Some(0)),
        // The reserve price applies: excess + used * 7 // 21.
        (TARGET, 6 << 17, u(1_000_000_000), Some(2_097_152)),
        // U64 overflow raises in the spec.
        (u64::MAX, 1, u(7), None),
        (TARGET, 1 << 62, two_200, None),
        // A price past 2^256 never lets the reserve price apply.
        (
            3_000_000_000,
            1 << 20,
            hex_u256(TWO_255),
            Some(2_999_213_568),
        ),
        // blob price 5209 at excess 10^8: the reserve applies from base fee 16 * 5209 + 1.
        (100_000_000, 1 << 17, u(16 * 5209), Some(98_296_064)),
        (100_000_000, 1 << 17, u(16 * 5209 + 1), Some(100_043_690)),
        // The largest excess whose price is at most (2^256 - 1) / 16, and the next one.
        (2_040_997_583, 1 << 17, U256::MAX, Some(2_041_041_273)),
        (2_040_997_584, 1 << 17, U256::MAX, Some(2_039_293_648)),
    ];
    for (excess, used, base_fee, expected) in cases {
        assert_eq!(
            calculate_excess_blob_gas::<Amsterdam>(&parent(excess, used, base_fee)),
            expected,
            "excess {excess} used {used} base fee {base_fee:?}"
        );
    }
}

#[test]
fn blob_gas_price_matches_the_spec() {
    let cases: [(u64, &str); 5] = [
        (0, "1"),
        (1, "1"),
        (11_684_671, "2"),
        (100_000_000, "1459"),
        (
            2_000_000_000,
            "7a9f19b74dbc094c6231e23741ccee6aef097c08e70dba49dded7f703d1dc9",
        ),
    ];
    for (excess, price) in cases {
        assert_eq!(
            blob_gas_price_up_to::<Amsterdam>(excess, U256::MAX),
            Some(hex_u256(price)),
            "{excess}"
        );
    }
    assert_eq!(
        blob_gas_price_up_to::<Amsterdam>(2_040_997_583, U256::MAX),
        Some(hex_u256(
            "ffffff7684092a7f6bcd745ba5121492190a763bdb8f404769d70926ee50327"
        ))
    );
    assert_eq!(
        blob_gas_price_up_to::<Amsterdam>(2_040_997_584, U256::MAX),
        Some(hex_u256(
            "1000000e618c1d68663bd3d04834805a0bac366b2cace7628dbd3fc583e60f15"
        ))
    );
    // Prices past the bound stop early instead of growing for billions of bits.
    assert_eq!(
        blob_gas_price_up_to::<Amsterdam>(3_000_000_000, U256::MAX),
        None
    );
    assert_eq!(blob_gas_price_up_to::<Amsterdam>(u64::MAX, U256::MAX), None);
    assert_eq!(
        blob_gas_price_up_to::<Amsterdam>(100_000_000, U256::from_u64(5208)),
        None
    );
    assert_eq!(
        blob_gas_price_up_to::<Amsterdam>(100_000_000, U256::from_u64(5209)),
        Some(U256::from_u64(5209))
    );
}

#[test]
fn each_header_rule_fails_at_header_validation() {
    let with = |change: fn(&mut Shape)| {
        let mut shape = passing_input();
        change(&mut shape);
        seal(&mut shape);
        run(&shape).1
    };
    assert_eq!(with(|_| {}), Stage::Execution);
    assert_eq!(
        with(|shape| shape.block_number = 0),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.block_number = 101),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.excess_blob_gas = 1),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.gas_used = 30_000_001),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.gas_limit = 30_029_296),
        Stage::HeaderValidation
    );
    assert_eq!(with(|shape| shape.gas_limit = 30_029_295), Stage::Execution);
    assert_eq!(
        with(|shape| shape.gas_limit = 4_999),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.base_fee_per_gas = uint256_le(8)),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(|shape| shape.timestamp = 1000),
        Stage::HeaderValidation
    );
    assert_eq!(with(|shape| shape.timestamp = 1001), Stage::Execution);
}

#[test]
fn parent_fields_wider_than_256_bits_are_refused() {
    let wide = {
        let mut digits = vec![0x01];
        digits.extend([0; 32]);
        digits
    };
    for field in [NUMBER, GAS_LIMIT, GAS_USED, BASE_FEE_PER_GAS] {
        let header = TestHeader::amsterdam().set(field, wide.clone());
        let encoded = header.encode();
        let decoded = stateless::header::decode_header(&encoded).unwrap();
        assert_eq!(Parent::of(&decoded), None, "field {field}");
    }
    let encoded = TestHeader::amsterdam().encode();
    let decoded = stateless::header::decode_header(&encoded).unwrap();
    assert_eq!(
        Parent::of(&decoded),
        Some(Parent {
            number: U256::from_u64(99),
            gas_limit: U256::from_u64(30_000_000),
            gas_used: U256::from_u64(15_000_000),
            timestamp: U256::from_u64(1000),
            base_fee_per_gas: U256::from_u64(7),
            blob_gas_used: 0,
            excess_blob_gas: 0,
        })
    );
}
