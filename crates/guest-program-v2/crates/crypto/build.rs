//! Writes the static secp256k1 tables of `src/secp256k1.rs` to `$OUT_DIR/secp256k1_tables.rs`:
//! `[d]G` and `[d](2^128 G)` for `d` in `0..=2^(RADIX_BITS - 1)`, and their negations `-[d]G`
//! and `-[d](2^128 G)` (the same x, `p - y`), affine `Point`s on
//! little-endian limbs (entry 0, the point at infinity, is all zero and never read). Plain u64 arithmetic modulo
//! `p`, no dependency; `tests` checks every entry against k256.

use std::fmt::Write as _;
use std::path::PathBuf;

/// The digit radix of the G part: one table entry per digit magnitude up to `RADIX / 2`.
const RADIX_BITS: u32 = 12;

type Limbs = [u64; 4];

const ZERO: Limbs = [0; 4];

/// p = 2^256 - 2^32 - 977.
const P: Limbs = [
    0xFFFF_FFFE_FFFF_FC2F,
    0xFFFF_FFFF_FFFF_FFFF,
    0xFFFF_FFFF_FFFF_FFFF,
    0xFFFF_FFFF_FFFF_FFFF,
];
const G_X: Limbs = [
    0x59F2_815B_16F8_1798,
    0x029B_FCDB_2DCE_28D9,
    0x55A0_6295_CE87_0B07,
    0x79BE_667E_F9DC_BBAC,
];
const G_Y: Limbs = [
    0x9C47_D08F_FB10_D4B8,
    0xFD17_B448_A685_5419,
    0x5DA4_FBFC_0E11_08A8,
    0x483A_DA77_26A3_C465,
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let half = 1usize << (RADIX_BITS - 1);
    let g = (G_X, G_Y);
    let mut g128 = g;
    for _ in 0..128 {
        g128 = double(&g128);
    }
    let mut out = String::new();
    writeln!(out, "pub(crate) const RADIX_BITS: u32 = {RADIX_BITS};").unwrap();
    for (name, base) in [("G_TABLE", g), ("G128_TABLE", g128)] {
        let mut points = vec![(ZERO, ZERO)];
        let mut point = base;
        for d in 1..=half {
            if d == 2 {
                point = double(&base);
            } else if d > 2 {
                point = add(&point, &base);
            }
            points.push(point);
        }
        // The negations: entry 0 stays the all-zero point at infinity.
        let negated: Vec<(Limbs, Limbs)> = points
            .iter()
            .enumerate()
            .map(|(d, (x, y))| {
                if d == 0 {
                    (ZERO, ZERO)
                } else {
                    (*x, sub(&P, y))
                }
            })
            .collect();
        for (table, entries) in [
            (name.to_string(), &points),
            (format!("{name}_NEG"), &negated),
        ] {
            writeln!(out, "pub(crate) static {table}: [Point; {}] = [", half + 1).unwrap();
            for (x, y) in entries {
                writeln!(
                    out,
                    "    Point {{ x: [{:#x}, {:#x}, {:#x}, {:#x}], y: [{:#x}, {:#x}, {:#x}, {:#x}] }},",
                    x[0], x[1], x[2], x[3], y[0], y[1], y[2], y[3]
                )
                .unwrap();
            }
            writeln!(out, "];").unwrap();
        }
    }
    let path = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("secp256k1_tables.rs");
    std::fs::write(path, out).unwrap();
}

/// `a + b` for two distinct points with distinct x.
fn add(a: &(Limbs, Limbs), b: &(Limbs, Limbs)) -> (Limbs, Limbs) {
    let slope = mul(&sub(&b.1, &a.1), &inv(&sub(&b.0, &a.0)));
    let x = sub(&sub(&mul(&slope, &slope), &a.0), &b.0);
    let y = sub(&mul(&slope, &sub(&a.0, &x)), &a.1);
    (x, y)
}

fn double(a: &(Limbs, Limbs)) -> (Limbs, Limbs) {
    let x_squared = mul(&a.0, &a.0);
    let numerator = add_mod(&add_mod(&x_squared, &x_squared), &x_squared);
    let slope = mul(&numerator, &inv(&add_mod(&a.1, &a.1)));
    let x = sub(&sub(&mul(&slope, &slope), &a.0), &a.0);
    let y = sub(&mul(&slope, &sub(&a.0, &x)), &a.1);
    (x, y)
}

fn add_mod(a: &Limbs, b: &Limbs) -> Limbs {
    let mut sum = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let total = u128::from(a[i]) + u128::from(b[i]) + carry;
        sum[i] = total as u64;
        carry = total >> 64;
    }
    if carry != 0 || !less(&sum, &P) {
        sum = sub_raw(&sum, &P);
    }
    sum
}

fn sub(a: &Limbs, b: &Limbs) -> Limbs {
    if less(a, b) {
        sub_raw(&add_raw(a, &P), b)
    } else {
        sub_raw(a, b)
    }
}

/// `a + b` modulo 2^256.
fn add_raw(a: &Limbs, b: &Limbs) -> Limbs {
    let mut sum = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let total = u128::from(a[i]) + u128::from(b[i]) + carry;
        sum[i] = total as u64;
        carry = total >> 64;
    }
    sum
}

/// `a - b` modulo 2^256.
fn sub_raw(a: &Limbs, b: &Limbs) -> Limbs {
    let mut difference = [0u64; 4];
    let mut borrow = 0u64;
    for i in 0..4 {
        let (step, first) = a[i].overflowing_sub(b[i]);
        let (step, second) = step.overflowing_sub(borrow);
        difference[i] = step;
        borrow = u64::from(first || second);
    }
    difference
}

fn less(a: &Limbs, b: &Limbs) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

/// `a * b mod p`, folding the high half with 2^256 = 2^32 + 977 (mod p).
fn mul(a: &Limbs, b: &Limbs) -> Limbs {
    let mut wide = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let total = u128::from(a[i]) * u128::from(b[j]) + u128::from(wide[i + j]) + carry;
            wide[i + j] = total as u64;
            carry = total >> 64;
        }
        wide[i + 4] = carry as u64;
    }
    let fold = |low: &[u64], high: &[u64]| -> [u64; 5] {
        let mut out = [0u64; 5];
        let mut carry = 0u128;
        for i in 0..4 {
            let total = u128::from(low[i]) + u128::from(high[i]) * 0x1_0000_03D1 + carry;
            out[i] = total as u64;
            carry = total >> 64;
        }
        out[4] = carry as u64;
        out
    };
    let once = fold(&wide[..4], &wide[4..]);
    let twice = fold(&once[..4], &[once[4], 0, 0, 0]);
    let mut result = [twice[0], twice[1], twice[2], twice[3]];
    if twice[4] != 0 {
        result = add_raw(&result, &[0x1_0000_03D1, 0, 0, 0]);
    }
    while !less(&result, &P) {
        result = sub_raw(&result, &P);
    }
    result
}

/// `a^(p - 2) mod p`.
fn inv(a: &Limbs) -> Limbs {
    let exponent = sub_raw(&P, &[2, 0, 0, 0]);
    let mut result = [1, 0, 0, 0];
    for i in (0..256).rev() {
        result = mul(&result, &result);
        if (exponent[i / 64] >> (i % 64)) & 1 == 1 {
            result = mul(&result, a);
        }
    }
    result
}
