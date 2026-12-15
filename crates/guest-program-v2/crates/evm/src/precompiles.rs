//! The precompiled contracts (`vm/precompiled_contracts/`): all 18, with the spec's gas, input
//! checks, failure modes and outputs, their cryptography through [`Crypto`].
//!
//! A precompile runs in place of a frame's code (`vm/interpreter.py:process_call`): it charges
//! the frame's gas and either leaves its output or raises an exceptional halt, which the frame
//! stack settles as any other (the forwarded gas consumed, no output, the frame's value transfer
//! undone). ECRECOVER and P256VERIFY fail softly: success with no output. Each exception is the
//! class the spec raises: `OutOfGasError` for every BN254 failure, `InvalidParameter` for
//! BLAKE2F's and the BLS12-381 operations', `KZGProofError` for POINT_EVALUATION's and the bare
//! `ExceptionalHalt` for a MODEXP operand past EIP-7823's limit.
//!
//! Input is read as `vm/memory.py:buffer_read` reads it, zeros past the end of the call data.
//! Nothing here allocates: inputs are read where they lie or copied into stack buffers, and
//! outputs go into the caller's [`OUTPUT_MAX`]-byte buffer, except IDENTITY's, which is the input
//! itself. The ZisK arm of [`Crypto`] allocates per call for MODEXP's result and for the pairs of
//! the pairings and MSMs; gas bounds each (a MODEXP result of `m` bytes costs at least 500 gas
//! and at most 0.21 bytes a gas, at 120 to 128-byte moduli; a pair at least 6,228 gas).

use crypto::{
    BLS12_G1_MSM_PAIR_LEN, BLS12_G2_MSM_PAIR_LEN, BLS12_PAIR_LEN, BN254_PAIR_LEN, Crypto,
    MODEXP_MAX_LEN,
};
use primitives::{Address, Aligned, U256};

use crate::interpreter::Exception;

/// The longest output kept in the caller's buffer: MODEXP's, at most `MODEXP_MAX_LEN` bytes.
pub const OUTPUT_MAX: usize = MODEXP_MAX_LEN;

/// `vm/gas.py:GasCosts`, the precompiles' part.
const GAS_ECRECOVER: u64 = 3_000;
const GAS_SHA256_BASE: u64 = 60;
const GAS_SHA256_PER_WORD: u64 = 12;
const GAS_RIPEMD160_BASE: u64 = 600;
const GAS_RIPEMD160_PER_WORD: u64 = 120;
const GAS_IDENTITY_BASE: u64 = 15;
const GAS_IDENTITY_PER_WORD: u64 = 3;
const GAS_ECADD: u64 = 150;
const GAS_ECMUL: u64 = 6_000;
const GAS_ECPAIRING_BASE: u64 = 45_000;
const GAS_ECPAIRING_PER_POINT: u64 = 34_000;
const GAS_BLAKE2F_PER_ROUND: u64 = 1;
const GAS_POINT_EVALUATION: u64 = 50_000;
const GAS_BLS_G1ADD: u64 = 375;
const GAS_BLS_G1MUL: u64 = 12_000;
const GAS_BLS_G1MAP: u64 = 5_500;
const GAS_BLS_G2ADD: u64 = 600;
const GAS_BLS_G2MUL: u64 = 22_500;
const GAS_BLS_G2MAP: u64 = 23_800;
const GAS_BLS_PAIRING_BASE: u64 = 37_700;
const GAS_BLS_PAIRING_PER_PAIR: u64 = 32_600;
const GAS_P256VERIFY: u64 = 6_900;

/// `modexp.py:gas_cost`'s floor.
const GAS_MODEXP_MIN: u64 = 500;

/// `bls12_381/__init__.py:G1_K_DISCOUNT`, by pair count from 1, and `G1_MAX_DISCOUNT` past it.
const G1_K_DISCOUNT: [u16; 128] = [
    1000, 949, 848, 797, 764, 750, 738, 728, 719, 712, 705, 698, 692, 687, 682, 677, 673, 669, 665,
    661, 658, 654, 651, 648, 645, 642, 640, 637, 635, 632, 630, 627, 625, 623, 621, 619, 617, 615,
    613, 611, 609, 608, 606, 604, 603, 601, 599, 598, 596, 595, 593, 592, 591, 589, 588, 586, 585,
    584, 582, 581, 580, 579, 577, 576, 575, 574, 573, 572, 570, 569, 568, 567, 566, 565, 564, 563,
    562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 551, 550, 549, 548, 547, 547, 546, 545,
    544, 543, 542, 541, 540, 540, 539, 538, 537, 536, 536, 535, 534, 533, 532, 532, 531, 530, 529,
    528, 528, 527, 526, 525, 525, 524, 523, 522, 522, 521, 520, 520, 519,
];
const G1_MAX_DISCOUNT: u16 = 519;

/// `G2_K_DISCOUNT` and `G2_MAX_DISCOUNT`.
const G2_K_DISCOUNT: [u16; 128] = [
    1000, 1000, 923, 884, 855, 832, 812, 796, 782, 770, 759, 749, 740, 732, 724, 717, 711, 704,
    699, 693, 688, 683, 679, 674, 670, 666, 663, 659, 655, 652, 649, 646, 643, 640, 637, 634, 632,
    629, 627, 624, 622, 620, 618, 615, 613, 611, 609, 607, 606, 604, 602, 600, 598, 597, 595, 593,
    592, 590, 589, 587, 586, 584, 583, 582, 580, 579, 578, 576, 575, 574, 573, 571, 570, 569, 568,
    567, 566, 565, 563, 562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 552, 551, 550, 549,
    548, 547, 546, 545, 545, 544, 543, 542, 541, 541, 540, 539, 538, 537, 537, 536, 535, 535, 534,
    533, 532, 532, 531, 530, 530, 529, 528, 528, 527, 526, 526, 525, 524, 524,
];
const G2_MAX_DISCOUNT: u16 = 524;

/// `point_evaluation.py`'s output: `FIELD_ELEMENTS_PER_BLOB` (4,096) and `BLS_MODULUS`, each
/// a 32-byte big-endian word.
const POINT_EVALUATION_OUTPUT: [u8; 64] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
    0x00, 0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8,
    0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00,
    0x01,
];

/// `VERSIONED_HASH_VERSION_KZG`.
const VERSIONED_HASH_VERSION_KZG: u8 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precompile {
    Ecrecover,
    Sha256,
    Ripemd160,
    Identity,
    Modexp,
    Bn254Add,
    Bn254Mul,
    Bn254Pairing,
    Blake2f,
    PointEvaluation,
    Bls12G1Add,
    Bls12G1Msm,
    Bls12G2Add,
    Bls12G2Msm,
    Bls12Pairing,
    Bls12MapFpToG1,
    Bls12MapFp2ToG2,
    P256Verify,
}

/// The 18 zero bytes that open every precompile's address, where [`Precompile::at`] compares
/// with them ([`Aligned`]).
static ZERO_PREFIX: Aligned<[u8; 18]> = Aligned([0; 18]);

impl Precompile {
    pub const ALL: [Precompile; 18] = [
        Precompile::Ecrecover,
        Precompile::Sha256,
        Precompile::Ripemd160,
        Precompile::Identity,
        Precompile::Modexp,
        Precompile::Bn254Add,
        Precompile::Bn254Mul,
        Precompile::Bn254Pairing,
        Precompile::Blake2f,
        Precompile::PointEvaluation,
        Precompile::Bls12G1Add,
        Precompile::Bls12G1Msm,
        Precompile::Bls12G2Add,
        Precompile::Bls12G2Msm,
        Precompile::Bls12Pairing,
        Precompile::Bls12MapFpToG1,
        Precompile::Bls12MapFp2ToG2,
        Precompile::P256Verify,
    ];

    /// The low two bytes of its address (`precompiled_contracts/__init__.py`).
    pub const fn address(self) -> u16 {
        match self {
            Self::Ecrecover => 0x01,
            Self::Sha256 => 0x02,
            Self::Ripemd160 => 0x03,
            Self::Identity => 0x04,
            Self::Modexp => 0x05,
            Self::Bn254Add => 0x06,
            Self::Bn254Mul => 0x07,
            Self::Bn254Pairing => 0x08,
            Self::Blake2f => 0x09,
            Self::PointEvaluation => 0x0a,
            Self::Bls12G1Add => 0x0b,
            Self::Bls12G1Msm => 0x0c,
            Self::Bls12G2Add => 0x0d,
            Self::Bls12G2Msm => 0x0e,
            Self::Bls12Pairing => 0x0f,
            Self::Bls12MapFpToG1 => 0x10,
            Self::Bls12MapFp2ToG2 => 0x11,
            Self::P256Verify => 0x100,
        }
    }

    /// The precompile at `address`, if one is (`mapping.py:PRE_COMPILED_CONTRACTS`). Every
    /// account access asks, so an ordinary address answers after one comparison.
    pub fn at(address: &Address) -> Option<Self> {
        let [prefix @ .., high, low] = address.0;
        if prefix != ZERO_PREFIX.0 {
            return None;
        }
        Some(match u16::from_be_bytes([high, low]) {
            0x01 => Self::Ecrecover,
            0x02 => Self::Sha256,
            0x03 => Self::Ripemd160,
            0x04 => Self::Identity,
            0x05 => Self::Modexp,
            0x06 => Self::Bn254Add,
            0x07 => Self::Bn254Mul,
            0x08 => Self::Bn254Pairing,
            0x09 => Self::Blake2f,
            0x0a => Self::PointEvaluation,
            0x0b => Self::Bls12G1Add,
            0x0c => Self::Bls12G1Msm,
            0x0d => Self::Bls12G2Add,
            0x0e => Self::Bls12G2Msm,
            0x0f => Self::Bls12Pairing,
            0x10 => Self::Bls12MapFpToG1,
            0x11 => Self::Bls12MapFp2ToG2,
            0x100 => Self::P256Verify,
            _ => return None,
        })
    }

    /// Its profile tags (`crypto::profile`): the whole call and the accelerator calls in it.
    /// Stable names, the keys of ziskemu's `-X` report.
    pub const fn profile_tags(self) -> (&'static str, &'static str) {
        match self {
            Self::Ecrecover => ("precompile_ecrecover", "precompile_ecrecover_zkvm"),
            Self::Sha256 => ("precompile_sha256", "precompile_sha256_zkvm"),
            Self::Ripemd160 => ("precompile_ripemd160", "precompile_ripemd160_zkvm"),
            Self::Identity => ("precompile_identity", "precompile_identity_zkvm"),
            Self::Modexp => ("precompile_modexp", "precompile_modexp_zkvm"),
            Self::Bn254Add => ("precompile_bn254_add", "precompile_bn254_add_zkvm"),
            Self::Bn254Mul => ("precompile_bn254_mul", "precompile_bn254_mul_zkvm"),
            Self::Bn254Pairing => ("precompile_bn254_pairing", "precompile_bn254_pairing_zkvm"),
            Self::Blake2f => ("precompile_blake2f", "precompile_blake2f_zkvm"),
            Self::PointEvaluation => (
                "precompile_point_evaluation",
                "precompile_point_evaluation_zkvm",
            ),
            Self::Bls12G1Add => ("precompile_bls12_g1add", "precompile_bls12_g1add_zkvm"),
            Self::Bls12G1Msm => ("precompile_bls12_g1msm", "precompile_bls12_g1msm_zkvm"),
            Self::Bls12G2Add => ("precompile_bls12_g2add", "precompile_bls12_g2add_zkvm"),
            Self::Bls12G2Msm => ("precompile_bls12_g2msm", "precompile_bls12_g2msm_zkvm"),
            Self::Bls12Pairing => ("precompile_bls12_pairing", "precompile_bls12_pairing_zkvm"),
            Self::Bls12MapFpToG1 => (
                "precompile_bls12_map_fp_to_g1",
                "precompile_bls12_map_fp_to_g1_zkvm",
            ),
            Self::Bls12MapFp2ToG2 => (
                "precompile_bls12_map_fp2_to_g2",
                "precompile_bls12_map_fp2_to_g2_zkvm",
            ),
            Self::P256Verify => ("precompile_p256verify", "precompile_p256verify_zkvm"),
        }
    }
}

/// What a precompile that succeeded leaves as its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// The input itself (IDENTITY).
    Input,
    /// The first bytes of the caller's buffer, this many.
    Buffer(usize),
}

/// Runs `precompile` on `input` with `gas_left`, which it charges, writing its output to
/// `output` or naming it [`Output::Input`]; an error is the exceptional halt it raises.
pub fn run<C: Crypto>(
    precompile: Precompile,
    input: &[u8],
    gas_left: &mut u64,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let mut meter = Meter(gas_left);
    match precompile {
        Precompile::Ecrecover => ecrecover(input, &mut meter, crypto, output),
        Precompile::Sha256 => {
            meter.charge_per_word(input, GAS_SHA256_BASE, GAS_SHA256_PER_WORD)?;
            put(output, &crypto.sha256(input).0)
        }
        Precompile::Ripemd160 => {
            meter.charge_per_word(input, GAS_RIPEMD160_BASE, GAS_RIPEMD160_PER_WORD)?;
            let mut padded = [0u8; 32];
            if let Some(tail) = padded.get_mut(12..) {
                tail.copy_from_slice(&crypto.ripemd160(input));
            }
            put(output, &padded)
        }
        Precompile::Identity => {
            meter.charge_per_word(input, GAS_IDENTITY_BASE, GAS_IDENTITY_PER_WORD)?;
            Ok(Output::Input)
        }
        Precompile::Modexp => modexp(input, &mut meter, crypto, output),
        Precompile::Bn254Add => {
            meter.charge(GAS_ECADD)?;
            let p1 = read::<64>(input, 0);
            let p2 = read::<64>(input, 64);
            let sum = crypto.bn254_g1_add(&p1, &p2).ok_or(Exception::OutOfGas)?;
            put(output, &sum)
        }
        Precompile::Bn254Mul => {
            meter.charge(GAS_ECMUL)?;
            let point = read::<64>(input, 0);
            let scalar = read::<32>(input, 64);
            let product = crypto
                .bn254_g1_mul(&point, &scalar)
                .ok_or(Exception::OutOfGas)?;
            put(output, &product)
        }
        Precompile::Bn254Pairing => {
            // Charged for whole pairs before the length is checked.
            let pairs = (input.len() / BN254_PAIR_LEN) as u64;
            meter.charge(
                GAS_ECPAIRING_PER_POINT
                    .saturating_mul(pairs)
                    .saturating_add(GAS_ECPAIRING_BASE),
            )?;
            if !input.len().is_multiple_of(BN254_PAIR_LEN) {
                return Err(Exception::OutOfGas);
            }
            let verified = crypto
                .bn254_pairing_check(input)
                .ok_or(Exception::OutOfGas)?;
            put(output, &verdict(verified))
        }
        Precompile::Blake2f => blake2f(input, &mut meter, crypto, output),
        Precompile::PointEvaluation => point_evaluation(input, &mut meter, crypto, output),
        Precompile::Bls12G1Add => {
            let (p1, p2) = halves::<128>(input).ok_or(Exception::InvalidParameter)?;
            meter.charge(GAS_BLS_G1ADD)?;
            let sum = crypto
                .bls12_g1_add(&p1, &p2)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &sum)
        }
        Precompile::Bls12G1Msm => {
            let pairs = whole_pairs(input, BLS12_G1_MSM_PAIR_LEN)?;
            meter.charge(msm_gas(
                pairs,
                GAS_BLS_G1MUL,
                &G1_K_DISCOUNT,
                G1_MAX_DISCOUNT,
            ))?;
            let sum = crypto
                .bls12_g1_msm(input)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &sum)
        }
        Precompile::Bls12G2Add => {
            let (p1, p2) = halves::<256>(input).ok_or(Exception::InvalidParameter)?;
            meter.charge(GAS_BLS_G2ADD)?;
            let sum = crypto
                .bls12_g2_add(&p1, &p2)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &sum)
        }
        Precompile::Bls12G2Msm => {
            let pairs = whole_pairs(input, BLS12_G2_MSM_PAIR_LEN)?;
            meter.charge(msm_gas(
                pairs,
                GAS_BLS_G2MUL,
                &G2_K_DISCOUNT,
                G2_MAX_DISCOUNT,
            ))?;
            let sum = crypto
                .bls12_g2_msm(input)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &sum)
        }
        Precompile::Bls12Pairing => {
            let pairs = whole_pairs(input, BLS12_PAIR_LEN)?;
            meter.charge(
                GAS_BLS_PAIRING_PER_PAIR
                    .saturating_mul(pairs)
                    .saturating_add(GAS_BLS_PAIRING_BASE),
            )?;
            let verified = crypto
                .bls12_pairing_check(input)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &verdict(verified))
        }
        Precompile::Bls12MapFpToG1 => {
            let fp: &[u8; 64] = input.try_into().map_err(|_| Exception::InvalidParameter)?;
            meter.charge(GAS_BLS_G1MAP)?;
            let point = crypto
                .bls12_map_fp_to_g1(fp)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &point)
        }
        Precompile::Bls12MapFp2ToG2 => {
            let fp2: &[u8; 128] = input.try_into().map_err(|_| Exception::InvalidParameter)?;
            meter.charge(GAS_BLS_G2MAP)?;
            let point = crypto
                .bls12_map_fp2_to_g2(fp2)
                .ok_or(Exception::InvalidParameter)?;
            put(output, &point)
        }
        Precompile::P256Verify => p256verify(input, &mut meter, crypto, output),
    }
}

/// The frame's execution gas, charged as `vm/gas.py:charge_gas` charges it.
struct Meter<'g>(&'g mut u64);

impl Meter<'_> {
    fn charge(&mut self, cost: u64) -> Result<(), Exception> {
        *self.0 = self.0.checked_sub(cost).ok_or(Exception::OutOfGas)?;
        Ok(())
    }

    /// `base + per_word * ceil32(len(input)) // 32`.
    fn charge_per_word(&mut self, input: &[u8], base: u64, per_word: u64) -> Result<(), Exception> {
        let words = input.len().div_ceil(32) as u64;
        self.charge(per_word.saturating_mul(words).saturating_add(base))
    }
}

/// `buffer_read(input, start, N)`: `N` bytes from `start`, zeros past the end of `input`.
fn read<const N: usize>(input: &[u8], start: usize) -> [u8; N] {
    let mut bytes = [0u8; N];
    for (out, byte) in bytes.iter_mut().zip(input.get(start..).unwrap_or_default()) {
        *out = *byte;
    }
    bytes
}

/// An input of exactly two `N`-byte points.
fn halves<const N: usize>(input: &[u8]) -> Option<([u8; N], [u8; N])> {
    let (first, second) = input.split_at_checked(N)?;
    Some((first.try_into().ok()?, second.try_into().ok()?))
}

/// The pair count of an MSM or pairing input, which must be a whole, non-zero number of pairs.
fn whole_pairs(input: &[u8], pair_len: usize) -> Result<u64, Exception> {
    if input.is_empty() || !input.len().is_multiple_of(pair_len) {
        return Err(Exception::InvalidParameter);
    }
    Ok((input.len() / pair_len) as u64)
}

/// `k * MUL * discount(k) // MULTIPLIER` (`bls12_g1_msm`, `bls12_g2_msm`).
fn msm_gas(pairs: u64, per_pair: u64, discounts: &[u16; 128], max_discount: u16) -> u64 {
    let discount = usize::try_from(pairs)
        .ok()
        .and_then(|pairs| pairs.checked_sub(1))
        .and_then(|index| discounts.get(index))
        .copied()
        .unwrap_or(max_discount);
    pairs
        .saturating_mul(per_pair)
        .saturating_mul(u64::from(discount))
        / 1000
}

/// A pairing check's 32-byte answer: 1 or 0.
fn verdict(verified: bool) -> [u8; 32] {
    let mut word = [0u8; 32];
    word[31] = u8::from(verified);
    word
}

/// Copies `bytes` to the start of `output`.
fn put(output: &mut [u8; OUTPUT_MAX], bytes: &[u8]) -> Result<Output, Exception> {
    let slot = output
        .get_mut(..bytes.len())
        .ok_or(Exception::ExceptionalHalt)?;
    slot.copy_from_slice(bytes);
    Ok(Output::Buffer(bytes.len()))
}

/// `ecrecover.py:ecrecover`: no output unless `v` is 27 or 28, `0 < r, s < n` and a key
/// recovers; a high `s` is accepted.
fn ecrecover<C: Crypto>(
    input: &[u8],
    meter: &mut Meter<'_>,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    meter.charge(GAS_ECRECOVER)?;
    let hash = primitives::B256(read::<32>(input, 0));
    let v = read::<32>(input, 32);
    let signature = read::<64>(input, 64);
    let (high, low) = v.split_at(31);
    let recovery_id = match low {
        [27] if high == [0; 31] => 0,
        [28] if high == [0; 31] => 1,
        _ => return Ok(Output::Buffer(0)),
    };
    // The crypto layer refuses r or s outside [1, n) and r that is no x-coordinate.
    let Some(address) = crypto.secp256k1_recover(&hash, &signature, recovery_id) else {
        return Ok(Output::Buffer(0));
    };
    let mut word = [0u8; 32];
    if let Some(tail) = word.get_mut(12..) {
        tail.copy_from_slice(&address.0);
    }
    put(output, &word)
}

/// The largest MODEXP input that reaches its operands: three lengths and three operands of at
/// most `MODEXP_MAX_LEN` bytes.
const MODEXP_INPUT_MAX: usize = 96 + 3 * MODEXP_MAX_LEN;

/// `modexp.py:modexp`: the three lengths, each at most EIP-7823's 1,024 bytes (checked before
/// any gas, and the reason ziskos's limits, an exponent of at most 8,192 bits among them, are
/// never reached), EIP-7883's gas, then the operands as `buffer_read` gives them.
fn modexp<C: Crypto>(
    input: &[u8],
    meter: &mut Meter<'_>,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let base_len = modexp_length(&read::<32>(input, 0))?;
    let exponent_len = modexp_length(&read::<32>(input, 32))?;
    let modulus_len = modexp_length(&read::<32>(input, 64))?;
    let exponent_start = 96 + base_len;
    // The exponent's first min(32, length) bytes as a number.
    let head_len = exponent_len.min(32);
    let mut head = [0u8; 32];
    let head_read = read::<32>(input, exponent_start);
    if let (Some(tail), Some(bytes)) = (head.get_mut(32 - head_len..), head_read.get(..head_len)) {
        tail.copy_from_slice(bytes);
    }
    meter.charge(modexp_gas(base_len, exponent_len, modulus_len, &head))?;
    if base_len == 0 && modulus_len == 0 {
        return Ok(Output::Buffer(0));
    }
    let end = exponent_start + exponent_len + modulus_len;
    match input.get(..end) {
        Some(operands) => modexp_result(
            operands,
            base_len,
            exponent_len,
            modulus_len,
            crypto,
            output,
        ),
        // Short call data: the operands read past its end are zeros. A copy only then, so a
        // well-formed call pays for none.
        None => modexp_padded(
            input,
            end,
            base_len,
            exponent_len,
            modulus_len,
            crypto,
            output,
        ),
    }
}

/// [`modexp`]'s operands from call data shorter than they are: a zero-padded copy of the first
/// `end` bytes.
fn modexp_padded<C: Crypto>(
    input: &[u8],
    end: usize,
    base_len: usize,
    exponent_len: usize,
    modulus_len: usize,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let mut padded = [0u8; MODEXP_INPUT_MAX];
    for (out, byte) in padded.iter_mut().zip(input) {
        *out = *byte;
    }
    let operands = padded.get(..end).ok_or(Exception::ExceptionalHalt)?;
    modexp_result(
        operands,
        base_len,
        exponent_len,
        modulus_len,
        crypto,
        output,
    )
}

/// `pow(base, exponent, modulus)` as `modulus_len` bytes, from `operands`, which hold the three
/// lengths and the three operands in full.
fn modexp_result<C: Crypto>(
    operands: &[u8],
    base_len: usize,
    exponent_len: usize,
    modulus_len: usize,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let rest = operands.get(96..).ok_or(Exception::ExceptionalHalt)?;
    let (base, rest) = rest
        .split_at_checked(base_len)
        .ok_or(Exception::ExceptionalHalt)?;
    let (exponent, rest) = rest
        .split_at_checked(exponent_len)
        .ok_or(Exception::ExceptionalHalt)?;
    let modulus = rest.get(..modulus_len).ok_or(Exception::ExceptionalHalt)?;
    let out = output
        .get_mut(..modulus_len)
        .ok_or(Exception::ExceptionalHalt)?;
    // The lengths are within EIP-7823's limit, the only input the primitive refuses.
    if !crypto.modexp(base, exponent, modulus, out) {
        return Err(Exception::ExceptionalHalt);
    }
    Ok(Output::Buffer(modulus_len))
}

/// A MODEXP length word: past 1,024 bytes the call halts (EIP-7823).
fn modexp_length(word: &[u8; 32]) -> Result<usize, Exception> {
    match U256::from_be_bytes(word).to_u64() {
        Some(value) if value <= MODEXP_MAX_LEN as u64 => Ok(value as usize),
        _ => Err(Exception::ExceptionalHalt),
    }
}

/// `modexp.py:gas_cost`: `max(500, complexity * iterations)` (EIP-7883).
fn modexp_gas(base_len: usize, exponent_len: usize, modulus_len: usize, head: &[u8; 32]) -> u64 {
    let max_len = base_len.max(modulus_len) as u64;
    let words = max_len.div_ceil(8);
    let complexity = if max_len > 32 { 2 * words * words } else { 16 };
    let head_bits = bit_length(head).saturating_sub(1);
    let iterations = if exponent_len <= 32 {
        head_bits
    } else {
        16 * (exponent_len as u64 - 32) + head_bits
    };
    complexity
        .saturating_mul(iterations.max(1))
        .max(GAS_MODEXP_MIN)
}

/// The bit length of a 32-byte big-endian number.
fn bit_length(word: &[u8; 32]) -> u64 {
    match word.iter().position(|byte| *byte != 0) {
        Some(index) => {
            let top = word.get(index).copied().unwrap_or(0);
            ((32 - index) * 8) as u64 - u64::from(top.leading_zeros())
        }
        None => 0,
    }
}

/// `blake2f.py:blake2f`: exactly 213 bytes (checked before gas), a round of gas each, and a
/// final-block flag of 0 or 1 (checked after).
fn blake2f<C: Crypto>(
    input: &[u8],
    meter: &mut Meter<'_>,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let input: &[u8; 213] = input.try_into().map_err(|_| Exception::InvalidParameter)?;
    let (rounds, rest) = input
        .split_first_chunk::<4>()
        .ok_or(Exception::InvalidParameter)?;
    let rounds = u32::from_be_bytes(*rounds);
    meter.charge(GAS_BLAKE2F_PER_ROUND.saturating_mul(u64::from(rounds)))?;
    let (words, flag) = rest.split_at(208);
    let last = match flag {
        [0] => false,
        [1] => true,
        _ => return Err(Exception::InvalidParameter),
    };
    let mut h = [0u64; 8];
    let mut m = [0u64; 16];
    let mut t = [0u64; 2];
    let (h_bytes, rest) = words.split_at(64);
    let (m_bytes, t_bytes) = rest.split_at(128);
    for (words, bytes) in [
        (&mut h[..], h_bytes),
        (&mut m[..], m_bytes),
        (&mut t[..], t_bytes),
    ] {
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
    }
    crypto.blake2f(rounds, &mut h, &m, &t, last);
    let mut state = [0u8; 64];
    for (chunk, word) in state.as_chunks_mut::<8>().0.iter_mut().zip(&h) {
        *chunk = word.to_le_bytes();
    }
    put(output, &state)
}

/// `point_evaluation.py:point_evaluation`: exactly 192 bytes (checked before gas), the
/// versioned hash `0x01 ‖ sha256(commitment)[1:]`, then the KZG proof; any failure is
/// `KZGProofError`.
fn point_evaluation<C: Crypto>(
    input: &[u8],
    meter: &mut Meter<'_>,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    let input: &[u8; 192] = input.try_into().map_err(|_| Exception::KzgProofError)?;
    let (versioned_hash, rest) = input.split_at(32);
    let (z, rest) = rest.split_at(32);
    let (y, rest) = rest.split_at(32);
    let (commitment, proof) = rest.split_at(48);
    meter.charge(GAS_POINT_EVALUATION)?;
    let mut expected = crypto.sha256(commitment).0;
    expected[0] = VERSIONED_HASH_VERSION_KZG;
    if expected[..] != *versioned_hash {
        return Err(Exception::KzgProofError);
    }
    let (Ok(commitment), Ok(z), Ok(y), Ok(proof)) = (
        commitment.try_into(),
        z.try_into(),
        y.try_into(),
        proof.try_into(),
    ) else {
        return Err(Exception::KzgProofError);
    };
    if !crypto.kzg_point_evaluation(commitment, z, y, proof) {
        return Err(Exception::KzgProofError);
    }
    put(output, &POINT_EVALUATION_OUTPUT)
}

/// `p256verify.py:p256verify`: gas first, then no output unless the input is exactly 160 bytes
/// and the signature verifies, every range and curve check in the crypto layer.
fn p256verify<C: Crypto>(
    input: &[u8],
    meter: &mut Meter<'_>,
    crypto: &C,
    output: &mut [u8; OUTPUT_MAX],
) -> Result<Output, Exception> {
    meter.charge(GAS_P256VERIFY)?;
    let Ok(input) = <&[u8; 160]>::try_from(input) else {
        return Ok(Output::Buffer(0));
    };
    let (hash, rest) = input.split_at(32);
    let (signature, key) = rest.split_at(64);
    let (Ok(hash), Ok(signature), Ok(key)) = (
        <[u8; 32]>::try_from(hash),
        <&[u8; 64]>::try_from(signature),
        <&[u8; 64]>::try_from(key),
    ) else {
        return Ok(Output::Buffer(0));
    };
    if !crypto.secp256r1_verify(&primitives::B256(hash), signature, key) {
        return Ok(Output::Buffer(0));
    }
    put(output, &verdict(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(number: u16) -> Address {
        let mut address = [0u8; 20];
        address[18..].copy_from_slice(&number.to_be_bytes());
        Address(address)
    }

    #[test]
    fn the_zero_prefix_is_18_zeros_on_a_word() {
        assert_eq!(ZERO_PREFIX.0, [0; 18]);
        assert_eq!(core::ptr::from_ref(&ZERO_PREFIX).addr() % 8, 0);
    }

    #[test]
    fn each_address_maps_to_its_precompile_and_no_other_does() {
        for precompile in Precompile::ALL {
            assert_eq!(Precompile::at(&at(precompile.address())), Some(precompile));
        }
        for number in [0x00, 0x12, 0x13, 0xff, 0xfe, 0x101, 0x1000, 0xffff] {
            assert_eq!(Precompile::at(&at(number)), None, "{number:#x}");
        }
        let mut high = at(0x01);
        high.0[0] = 1;
        assert_eq!(Precompile::at(&high), None);
        let mut tags: Vec<&str> = Precompile::ALL
            .iter()
            .flat_map(|precompile| {
                let (name, accelerators) = precompile.profile_tags();
                [name, accelerators]
            })
            .collect();
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(tags.len(), 36);
    }

    #[test]
    fn short_input_reads_as_zeros() {
        assert_eq!(read::<4>(&[1, 2], 0), [1, 2, 0, 0]);
        assert_eq!(read::<4>(&[1, 2, 3], 2), [3, 0, 0, 0]);
        assert_eq!(read::<4>(&[1, 2], 9), [0; 4]);
    }

    #[test]
    fn modexp_gas_follows_eip_7883() {
        let head = |value: u64| {
            let mut word = [0u8; 32];
            word[24..].copy_from_slice(&value.to_be_bytes());
            word
        };
        // Up to 32 bytes the complexity is 16, so the floor of 500 wins below 32 iterations.
        assert_eq!(modexp_gas(32, 32, 32, &head(3)), 500);
        assert_eq!(modexp_gas(1, 1, 1, &[0; 32]), 500);
        // 33 bytes: 2 * ceil(33 / 8)^2 = 50 a iteration.
        assert_eq!(modexp_gas(33, 1, 1, &head(1 << 20)), 50 * 20);
        assert_eq!(modexp_gas(1, 1, 33, &head(1 << 20)), 50 * 20);
        // A long exponent: 16 per byte past 32, plus the head's bit length less one.
        assert_eq!(modexp_gas(64, 40, 64, &head(1)), 2 * 64 * (16 * 8));
        assert_eq!(modexp_gas(64, 40, 64, &head(5)), 2 * 64 * (16 * 8 + 2));
        let mut top = [0u8; 32];
        top[0] = 0x80;
        assert_eq!(
            modexp_gas(1024, 1024, 1024, &top),
            2 * 128 * 128 * (16 * 992 + 255)
        );
        assert_eq!(bit_length(&top), 256);
        assert_eq!(bit_length(&head(1)), 1);
        assert_eq!(bit_length(&[0; 32]), 0);
    }

    #[test]
    fn modexp_lengths_past_1024_or_64_bits_halt() {
        let length = |value: u64| {
            let mut word = [0u8; 32];
            word[24..].copy_from_slice(&value.to_be_bytes());
            word
        };
        assert_eq!(modexp_length(&length(1024)), Ok(1024));
        assert_eq!(modexp_length(&length(0)), Ok(0));
        assert_eq!(
            modexp_length(&length(1025)),
            Err(Exception::ExceptionalHalt)
        );
        assert_eq!(
            modexp_length(&length(1 << 16)),
            Err(Exception::ExceptionalHalt)
        );
        let mut high = length(1);
        high[0] = 1;
        assert_eq!(modexp_length(&high), Err(Exception::ExceptionalHalt));
    }

    #[test]
    fn a_modexp_length_with_any_high_byte_set_halts() {
        for index in 0..30 {
            for bit in [0x01, 0x80] {
                let mut word = [0u8; 32];
                word[31] = 1;
                word[index] = bit;
                assert_eq!(
                    modexp_length(&word),
                    Err(Exception::ExceptionalHalt),
                    "byte {index} = {bit:#x}"
                );
            }
        }
        let mut word = [0u8; 32];
        word[30] = 0x04;
        assert_eq!(modexp_length(&word), Ok(1024));
        word[31] = 0x01;
        assert_eq!(modexp_length(&word), Err(Exception::ExceptionalHalt));
        word[30] = 0x03;
        word[31] = 0xff;
        assert_eq!(modexp_length(&word), Ok(1023));
    }

    #[test]
    fn msm_gas_uses_the_discount_of_its_pair_count() {
        assert_eq!(
            msm_gas(1, GAS_BLS_G1MUL, &G1_K_DISCOUNT, G1_MAX_DISCOUNT),
            12_000
        );
        assert_eq!(
            msm_gas(2, GAS_BLS_G1MUL, &G1_K_DISCOUNT, G1_MAX_DISCOUNT),
            22_776
        );
        assert_eq!(
            msm_gas(128, GAS_BLS_G1MUL, &G1_K_DISCOUNT, G1_MAX_DISCOUNT),
            128 * 12_000 * 519 / 1000
        );
        assert_eq!(
            msm_gas(129, GAS_BLS_G1MUL, &G1_K_DISCOUNT, G1_MAX_DISCOUNT),
            129 * 12_000 * 519 / 1000
        );
        assert_eq!(
            msm_gas(2, GAS_BLS_G2MUL, &G2_K_DISCOUNT, G2_MAX_DISCOUNT),
            45_000
        );
        assert_eq!(
            msm_gas(1000, GAS_BLS_G2MUL, &G2_K_DISCOUNT, G2_MAX_DISCOUNT),
            1000 * 22_500 * 524 / 1000
        );
    }

    #[test]
    fn point_evaluation_output_is_the_blob_size_and_modulus() {
        assert_eq!(&POINT_EVALUATION_OUTPUT[..32], &{
            let mut word = [0u8; 32];
            word[30] = 0x10;
            word
        });
        assert_eq!(
            primitives::hex::encode(&POINT_EVALUATION_OUTPUT[32..]),
            "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001"
        );
    }
}
