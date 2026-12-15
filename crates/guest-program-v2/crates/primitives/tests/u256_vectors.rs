//! U256 against vectors computed with Python's arbitrary-precision integers (`data/u256.json`):
//! each line is an operation, its operands and the EVM's result, all hex.

use primitives::{U256, hex};

const VECTORS: &str = include_str!("data/u256.json");

fn parse_value(text: &str) -> U256 {
    assert!(text.len() <= 64, "value wider than 256 bits: {text}");
    let padded = format!("{text:0>64}");
    let bytes: [u8; 32] = hex::decode(&padded)
        .unwrap_or_else(|| panic!("not hex: {text}"))
        .try_into()
        .unwrap();
    U256::from_be_bytes(&bytes)
}

fn flag(condition: bool) -> U256 {
    U256::from_u64(condition as u64)
}

fn evaluate(op: &str, operands: &[U256]) -> U256 {
    match (op, operands) {
        ("add", [x, y]) => x.wrapping_add(*y),
        ("sub", [x, y]) => x.wrapping_sub(*y),
        ("mul", [x, y]) => x.wrapping_mul(*y),
        ("div", [x, y]) => x.div_rem(*y).0,
        ("mod", [x, y]) => x.div_rem(*y).1,
        ("sdiv", [x, y]) => x.signed_div(*y),
        ("smod", [x, y]) => x.signed_rem(*y),
        ("addmod", [x, y, z]) => x.add_mod(*y, *z),
        ("mulmod", [x, y, z]) => x.mul_mod(*y, *z),
        ("exp", [base, exponent]) => base.wrapping_pow(*exponent),
        ("signextend", [byte_num, value]) => value.sign_extend(*byte_num),
        ("lt", [x, y]) => flag(x < y),
        ("gt", [x, y]) => flag(x > y),
        ("slt", [x, y]) => flag(x.signed_cmp(y).is_lt()),
        ("sgt", [x, y]) => flag(x.signed_cmp(y).is_gt()),
        ("eq", [x, y]) => flag(x == y),
        ("iszero", [x]) => flag(x.is_zero()),
        ("and", [x, y]) => *x & *y,
        ("or", [x, y]) => *x | *y,
        ("xor", [x, y]) => *x ^ *y,
        ("not", [x]) => !*x,
        ("byte", [index, word]) => word.byte_at(*index),
        ("shl", [shift, value]) => value.shift_left(*shift),
        ("shr", [shift, value]) => value.shift_right(*shift),
        ("sar", [shift, value]) => value.arithmetic_shift_right(*shift),
        ("clz", [x]) => U256::from_u64(x.leading_zeros().into()),
        _ => panic!("unknown vector: {op} with {} operands", operands.len()),
    }
}

#[test]
fn u256_matches_python_big_integer_vectors() {
    let count: usize = VECTORS
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .expect("u256.json has a count line");
    let mut checked = 0;
    let mut failures = Vec::new();
    for line in VECTORS
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
    {
        let fields: Vec<&str> = line
            .trim_end_matches(',')
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(", ")
            .map(|field| field.trim_matches('"'))
            .collect();
        let (op, values) = fields.split_first().expect("a vector has an operation");
        let (expected, operands) = values.split_last().expect("a vector has a result");
        let operands: Vec<U256> = operands.iter().map(|value| parse_value(value)).collect();
        let got = evaluate(op, &operands);
        if got != parse_value(expected) {
            failures.push(format!("{op}{operands:?}: got {got:?}, want 0x{expected}"));
        }
        checked += 1;
    }
    assert_eq!(checked, count, "vectors read versus the file's count");
    assert!(
        failures.is_empty(),
        "{} of {checked} vectors failed:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}
