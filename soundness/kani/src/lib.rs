//! Pure-Rust independent reference oracles, raw-EVM basic-block envelope verifier, and bounded
//! Kani proof harnesses (`#[cfg(kani)]`) for Soundness `P1.1` / `P1.G1`.
//!
//! Strictly `#![forbid(unsafe_code)]`, zero leakage into root `Cargo.toml` or production builds.

#![forbid(unsafe_code)]

use ethrex_common::{U256, types::BYTECODE_PADDING};
use ethrex_levm::basic_block::{
    BasicBlockMeta, BasicBlockTable, FUSED_BLOCK_SENTINEL, QUICKENED_ESCAPE_SENTINEL,
};

/// BN254 scalar field modulus `Fr` (`21888242871839275222246405745257275088548364400416034343698204186575808495617`).
pub const BN254_FR: U256 = U256([
    0x43e1_f593_f000_0001,
    0x2833_e848_79b9_7091,
    0xb850_45b6_8181_585d,
    0x3064_4e72_e131_a029,
]);

/// BN254 base field modulus `Fq` (`21888242871839275222246405745257275088696311157297823662689037894645226208583`).
pub const BN254_FQ: U256 = U256([
    0x3c20_8c16_d87c_fd47,
    0x9781_6a91_6871_ca8d,
    0xb850_45b6_8181_585d,
    0x3064_4e72_e131_a029,
]);

/// Deterministic, architecture-independent SplitMix64 PRNG.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Architecture-independent uniform index in `0..bound` (never casts before modulo).
    pub fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "SplitMix64::next_usize requires bound > 0");
        (self.next_u64() % (bound as u64)) as usize
    }

    pub fn next_u256(&mut self) -> U256 {
        U256([
            self.next_u64(),
            self.next_u64(),
            self.next_u64(),
            self.next_u64(),
        ])
    }
}

/// Independent pure-Rust 512-bit unsigned integer (8 little-endian 64-bit limbs) using simple
/// schoolbook multiplication and bit-by-bit restoring binary long division — completely
/// independent of Knuth Algorithm D (`u256_div.rs`), BN254 Barrett reduction, and `revm`/`ruint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BigUint512 {
    pub limbs: [u64; 8],
}

impl BigUint512 {
    pub const ZERO: Self = Self { limbs: [0; 8] };

    pub const fn from_u256(v: U256) -> Self {
        Self {
            limbs: [v.0[0], v.0[1], v.0[2], v.0[3], 0, 0, 0, 0],
        }
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.iter().all(|&w| w == 0)
    }

    pub fn low_u256(&self) -> U256 {
        U256([self.limbs[0], self.limbs[1], self.limbs[2], self.limbs[3]])
    }

    pub fn high_u256(&self) -> U256 {
        U256([self.limbs[4], self.limbs[5], self.limbs[6], self.limbs[7]])
    }

    pub fn fits_u256(&self) -> bool {
        (self.limbs[4] | self.limbs[5] | self.limbs[6] | self.limbs[7]) == 0
    }

    pub fn add_overflowing(&self, rhs: &Self) -> (Self, bool) {
        let mut out = Self::ZERO;
        let mut carry = 0u128;
        let mut i = 0usize;
        while i < 8 {
            let sum = u128::from(self.limbs[i]) + u128::from(rhs.limbs[i]) + carry;
            out.limbs[i] = sum as u64;
            carry = sum >> 64;
            i += 1;
        }
        (out, carry != 0)
    }

    pub fn bit(&self, idx: usize) -> bool {
        let limb = idx / 64;
        let off = idx % 64;
        limb < 8 && ((self.limbs[limb] >> off) & 1) != 0
    }

    pub fn set_bit(&mut self, idx: usize) {
        let limb = idx / 64;
        let off = idx % 64;
        if limb < 8 {
            self.limbs[limb] |= 1u64 << off;
        }
    }

    /// Exact number of significant bits (`0` for zero, `1..=512` otherwise).
    pub fn bit_len(&self) -> usize {
        let mut i = 8usize;
        while i > 0 {
            i -= 1;
            let w = self.limbs[i];
            if w != 0 {
                return i * 64 + (64 - w.leading_zeros() as usize);
            }
        }
        0
    }

    pub fn ge_u256(&self, rhs: U256) -> bool {
        if (self.limbs[4] | self.limbs[5] | self.limbs[6] | self.limbs[7]) != 0 {
            return true;
        }
        let mut i = 4usize;
        while i > 0 {
            i -= 1;
            if self.limbs[i] != rhs.0[i] {
                return self.limbs[i] > rhs.0[i];
            }
        }
        true
    }

    /// Exact 512-bit `self - rhs`, assuming `self >= rhs`.
    pub fn sub_u256_in_place(&mut self, rhs: U256) {
        let mut borrow = 0u128;
        let mut i = 0usize;
        while i < 8 {
            let b = if i < 4 { u128::from(rhs.0[i]) } else { 0u128 };
            let a = u128::from(self.limbs[i]);
            let sub = b + borrow;
            if a >= sub {
                self.limbs[i] = (a - sub) as u64;
                borrow = 0;
            } else {
                self.limbs[i] = ((1u128 << 64) + a - sub) as u64;
                borrow = 1;
            }
            i += 1;
        }
        debug_assert_eq!(borrow, 0);
    }

    /// Shift left by 1 bit and insert `lsb` at bit 0 (returns carry out of bit 511).
    pub fn shl1_with_bit(&mut self, lsb: bool) -> bool {
        let mut carry = u64::from(lsb);
        let mut i = 0usize;
        while i < 8 {
            let next_carry = self.limbs[i] >> 63;
            self.limbs[i] = (self.limbs[i] << 1) | carry;
            carry = next_carry;
            i += 1;
        }
        carry != 0
    }

    /// Exact `a + b` as 512-bit integer (at most 257 bits).
    pub fn add_u256(a: U256, b: U256) -> Self {
        let mut out = Self::ZERO;
        let mut carry = 0u128;
        let mut i = 0usize;
        while i < 4 {
            let sum = u128::from(a.0[i]) + u128::from(b.0[i]) + carry;
            out.limbs[i] = sum as u64;
            carry = sum >> 64;
            i += 1;
        }
        out.limbs[4] = carry as u64;
        out
    }

    /// Exact `a + b` for two 512-bit integers (panics on >512-bit overflow).
    pub fn add_512(a: Self, b: Self) -> Self {
        let mut out = Self::ZERO;
        let mut carry = 0u128;
        let mut i = 0usize;
        while i < 8 {
            let sum = u128::from(a.limbs[i]) + u128::from(b.limbs[i]) + carry;
            out.limbs[i] = sum as u64;
            carry = sum >> 64;
            i += 1;
        }
        assert_eq!(carry, 0, "BigUint512::add_512 overflowed 512 bits");
        out
    }

    /// Exact `a * b` as 512-bit integer via elementary schoolbook multiplication.
    pub fn mul_u256(a: U256, b: U256) -> Self {
        let mut out = Self::ZERO;
        let mut i = 0usize;
        while i < 4 {
            let ai = u128::from(a.0[i]);
            let mut carry = 0u128;
            let mut j = 0usize;
            while j < 4 {
                let prod = ai * u128::from(b.0[j]) + u128::from(out.limbs[i + j]) + carry;
                out.limbs[i + j] = prod as u64;
                carry = prod >> 64;
                j += 1;
            }
            out.limbs[i + 4] = carry as u64;
            i += 1;
        }
        out
    }

    /// Bit-by-bit restoring binary long division of a 512-bit dividend by a 256-bit divisor.
    /// Completely independent of Knuth Algorithm D and Barrett reduction.
    /// Loops strictly `self.bit_len()` times (`<= 257` for `add_u256`, `<= 512` for `mul_u256`).
    pub fn div_rem_u256(&self, divisor: U256) -> (Self, U256) {
        if divisor.is_zero() {
            return (Self::ZERO, U256::zero());
        }
        let mut q = Self::ZERO;
        let mut r = Self::ZERO;
        let mut bit_idx = self.bit_len();
        while bit_idx > 0 {
            bit_idx -= 1;
            let _ = r.shl1_with_bit(self.bit(bit_idx));
            if r.ge_u256(divisor) {
                r.sub_u256_in_place(divisor);
                q.set_bit(bit_idx);
            }
        }
        debug_assert!((r.limbs[4] | r.limbs[5] | r.limbs[6] | r.limbs[7]) == 0);
        (q, r.low_u256())
    }
}

/// Reference unsigned 256-bit `(div, rem)` using pure restoring binary division.
pub fn ref_div_rem_256(a: U256, b: U256) -> (U256, U256) {
    if b.is_zero() {
        return (U256::zero(), U256::zero());
    }
    let (q, r) = BigUint512::from_u256(a).div_rem_u256(b);
    (q.low_u256(), r)
}

/// Reference exact `(a + b) mod m` over 512-bit integers (`0` when `m == 0`).
pub fn ref_add_mod_256(a: U256, b: U256, m: U256) -> U256 {
    if m.is_zero() {
        return U256::zero();
    }
    BigUint512::add_u256(a, b).div_rem_u256(m).1
}

/// Reference exact `(a * b) mod m` over 512-bit integers (`0` when `m == 0`).
pub fn ref_mul_mod_256(a: U256, b: U256, m: U256) -> U256 {
    if m.is_zero() {
        return U256::zero();
    }
    BigUint512::mul_u256(a, b).div_rem_u256(m).1
}

fn twos_complement_neg(x: U256) -> U256 {
    (!x).overflowing_add(U256::one()).0
}

fn is_negative_i256(x: U256) -> bool {
    (x.0[3] >> 63) != 0
}

/// Reference EVM `SDIV` (`0x05`) per Yellow Paper (truncates toward zero; `MIN / -1 == MIN`, `x / 0 == 0`).
pub fn ref_sdiv_256(a: U256, b: U256) -> U256 {
    if b.is_zero() {
        return U256::zero();
    }
    let min_i256 = U256([0, 0, 0, 1u64 << 63]);
    if a == min_i256 && b == U256::MAX {
        return min_i256;
    }
    let neg_a = is_negative_i256(a);
    let neg_b = is_negative_i256(b);
    let abs_a = if neg_a { twos_complement_neg(a) } else { a };
    let abs_b = if neg_b { twos_complement_neg(b) } else { b };
    let (q, _) = ref_div_rem_256(abs_a, abs_b);
    if neg_a ^ neg_b {
        twos_complement_neg(q)
    } else {
        q
    }
}

/// Reference EVM `SMOD` (`0x07`) per Yellow Paper (sign matches dividend; `x % 0 == 0`).
pub fn ref_smod_256(a: U256, b: U256) -> U256 {
    if b.is_zero() {
        return U256::zero();
    }
    let neg_a = is_negative_i256(a);
    let neg_b = is_negative_i256(b);
    let abs_a = if neg_a { twos_complement_neg(a) } else { a };
    let abs_b = if neg_b { twos_complement_neg(b) } else { b };
    let (_, r) = ref_div_rem_256(abs_a, abs_b);
    if neg_a && !r.is_zero() {
        twos_complement_neg(r)
    } else {
        r
    }
}

/// Reference EVM `EXP` (`0x0a`): `base^exp mod 2^256` (`0^0 == 1`).
pub fn ref_exp_256(mut base: U256, exp: U256) -> U256 {
    let mut acc = U256::one();
    let mut bit = 0usize;
    while bit < 256 {
        if ((exp.0[bit / 64] >> (bit % 64)) & 1) != 0 {
            acc = BigUint512::mul_u256(acc, base).low_u256();
        }
        base = BigUint512::mul_u256(base, base).low_u256();
        bit += 1;
    }
    acc
}

/// Reference EIP-7939 `CLZ` (`0x1e`): leading zeros in 256-bit word (`CLZ(0) == 256`).
pub fn ref_clz_256(x: U256) -> U256 {
    let mut i = 4usize;
    let mut count = 0u64;
    while i > 0 {
        i -= 1;
        let w = x.0[i];
        if w != 0 {
            return U256::from(count + u64::from(w.leading_zeros()));
        }
        count += 64;
    }
    U256::from(256u64)
}

/// Reference EVM `SIGNEXTEND` (`0x0b`).
pub fn ref_signextend_256(byte_idx: U256, val: U256) -> U256 {
    if byte_idx >= U256::from(31u64) {
        return val;
    }
    let bit_pos = (byte_idx.low_u64() as usize) * 8 + 7;
    let sign_bit = ((val.0[bit_pos / 64] >> (bit_pos % 64)) & 1) != 0;
    let mask = (U256::one() << (bit_pos + 1)) - U256::one();
    if sign_bit { val | !mask } else { val & mask }
}

/// Reference EVM `SHL` (`0x1b`): `val << shift` (`0` for `shift >= 256`).
pub fn ref_shl_256(shift: U256, val: U256) -> U256 {
    if shift >= U256::from(256u64) {
        U256::zero()
    } else {
        val << (shift.low_u64() as usize)
    }
}

/// Reference EVM `SHR` (`0x1c`): logical `val >> shift` (`0` for `shift >= 256`).
pub fn ref_shr_256(shift: U256, val: U256) -> U256 {
    if shift >= U256::from(256u64) {
        U256::zero()
    } else {
        val >> (shift.low_u64() as usize)
    }
}

/// Reference EVM `SAR` (`0x1d`): arithmetic signed shift right.
pub fn ref_sar_256(shift: U256, val: U256) -> U256 {
    let is_neg = is_negative_i256(val);
    if shift >= U256::from(256u64) {
        return if is_neg { U256::MAX } else { U256::zero() };
    }
    let s = shift.low_u64() as usize;
    if s == 0 {
        return val;
    }
    let logical = val >> s;
    if is_neg {
        let sign_fill = U256::MAX << (256 - s);
        logical | sign_fill
    } else {
        logical
    }
}

// ===========================================================================
// Independent Raw-EVM Basic-Block Envelope Oracle (P0-1 & P1-3)
// ===========================================================================

/// Independently reconstructed gas and stack envelope for a raw EVM basic block `[start_pc..end_pc)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvmBlockEnvelope {
    pub gas: u16,
    pub min_stack: u8,
    pub max_growth: u8,
    pub op_count: usize,
    pub ends_with_static_jump: bool,
}

/// Independent Yellow Paper / Shanghai+ opcode specification for fusible pure/memory/calldata
/// opcodes: `(static_gas, min_stack_required, net_stack_delta, pc_step)`.
fn raw_evm_fusible_op_spec(op: u8) -> Option<(u32, i32, i32, usize)> {
    match op {
        // POP
        0x50 => Some((2, 1, -1, 1)),
        // PUSH0 (EIP-3855)
        0x5f => Some((2, 0, 1, 1)),
        // PUSH1..=PUSH32
        0x60..=0x7f => Some((3, 0, 1, 1 + usize::from(op - 0x5f))),
        // DUP1..=DUP16
        0x80..=0x8f => Some((3, i32::from(op - 0x7f), 1, 1)),
        // SWAP1..=SWAP16
        0x90..=0x9f => Some((3, i32::from(op - 0x8f) + 1, 0, 1)),
        // ADD, SUB, LT, GT, SLT, SGT, EQ, AND, OR, XOR, BYTE, SHL, SHR, SAR (VeryLow = 3 gas)
        0x01 | 0x03 | 0x10..=0x14 | 0x16..=0x18 | 0x1a..=0x1d => Some((3, 2, -1, 1)),
        // ISZERO, NOT (VeryLow = 3 gas, unary)
        0x15 | 0x19 => Some((3, 1, 0, 1)),
        // MUL, DIV, MOD (Low = 5 gas)
        0x02 | 0x04 | 0x06 => Some((5, 2, -1, 1)),
        // Base (2 gas) pure frame/env pushes:
        // ADDRESS, ORIGIN, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, GASPRICE,
        // RETURNDATASIZE, NUMBER, CHAINID, BASEFEE, PC, MSIZE
        0x30 | 0x32 | 0x33 | 0x34 | 0x36 | 0x38 | 0x3a | 0x3d | 0x43 | 0x46 | 0x48 | 0x58
        | 0x59 => Some((2, 0, 1, 1)),
        // CALLDATALOAD (3 gas)
        0x35 => Some((3, 1, 0, 1)),
        // In-bounds fast-path MLOAD (3 gas) & MSTORE (3 gas)
        0x51 => Some((3, 1, 0, 1)),
        0x52 => Some((3, 2, -2, 1)),
        _ => None,
    }
}

/// Independently computes EVM `JUMPDEST` instruction boundaries over raw `code` (skipping ONLY
/// `PUSH1..=PUSH32` immediate payloads, matching `Code::compute_jumpdests` in
/// `crates/common/types/account.rs`).
pub fn compute_jumpdest_boundaries(code: &[u8]) -> Vec<bool> {
    let mut is_boundary = vec![false; code.len()];
    let mut cursor = 0usize;
    while cursor < code.len() {
        is_boundary[cursor] = true;
        let op = code[cursor];
        let step = if (0x60..=0x7f).contains(&op) {
            1 + usize::from(op - 0x5f)
        } else {
            1
        };
        cursor += step;
    }
    is_boundary
}

/// Independently computes quickening traversal boundaries over raw `code`, matching
/// `basic_block.rs:1950-1959` (`PUSH1..=PUSH32` immediates plus EIP-8024 `0xE6..=0xE8` 1-byte
/// immediate when next byte != `0x5B`).
pub fn compute_quickening_boundaries(code: &[u8]) -> Vec<bool> {
    let mut is_boundary = vec![false; code.len()];
    let mut cursor = 0usize;
    while cursor < code.len() {
        is_boundary[cursor] = true;
        let op = code[cursor];
        let step = if (0x60..=0x7f).contains(&op) {
            1 + usize::from(op - 0x5f)
        } else if matches!(op, 0xe6..=0xe8) && code.get(cursor + 1).copied() != Some(0x5b) {
            2
        } else {
            1
        };
        cursor += step;
    }
    is_boundary
}

/// Independently reconstructs `(gas, min_stack, max_growth)` directly from the raw EVM bytecode
/// slice `code[start_pc .. end_pc)` (with EVM zero-padding for truncated trailing `PUSHn`).
/// Uses `jumpdest_boundaries` (PUSH-only scan matching `Code::compute_jumpdests`) to validate
/// static `JUMP`/`JUMPI` targets.
///
/// Rejects any block containing non-fusible opcodes, interior `JUMPDEST`s, invalid static jump
/// targets, or envelopes exceeding `BasicBlockMeta` bounds.
pub fn reconstruct_raw_evm_block_envelope(
    code: &[u8],
    jumpdest_boundaries: &[bool],
    start_pc: usize,
    end_pc: usize,
) -> Result<RawEvmBlockEnvelope, String> {
    if start_pc >= code.len() || end_pc <= start_pc {
        return Err(format!(
            "invalid block PC span [{start_pc}..{end_pc}) for len={}",
            code.len()
        ));
    }
    let mut cur = start_pc;
    let mut total_gas = 0u32;
    let mut depth = 0i32;
    let mut min_stack = 0i32;
    let mut max_growth = 0i32;
    let mut op_count = 0usize;
    let mut prev_push_dest: Option<usize> = None;
    let mut ends_with_static_jump = false;

    while cur < end_pc {
        if cur >= code.len() {
            return Err(format!(
                "block stepped to pc={cur} >= code.len()={} before end_pc={end_pc}",
                code.len()
            ));
        }
        let op = code[cur];
        if op == 0x5b {
            if cur != start_pc {
                return Err(format!(
                    "interior JUMPDEST at pc={cur} in block @{start_pc}"
                ));
            }
            total_gas += 1;
            op_count += 1;
            cur += 1;
            prev_push_dest = None;
            continue;
        }
        if (op == 0x56 || op == 0x57) && cur + 1 == end_pc {
            let dest = prev_push_dest.ok_or_else(|| {
                format!("jump terminator at pc={cur} was not preceded by PUSH1/PUSH2")
            })?;
            if dest >= code.len() || !jumpdest_boundaries[dest] || code[dest] != 0x5b {
                return Err(format!(
                    "static jump terminator at pc={cur} targets non-JUMPDEST dest={dest}"
                ));
            }
            // Preceding PUSH1/PUSH2 already added +3 gas and peaked `depth + 1`.
            // JUMP pops 1 (target), costs 8 + 1 (landing JUMPDEST reservation).
            // JUMPI pops 2 (target, cond), costs 10 + 1 (landing JUMPDEST reservation).
            let (req, delta, jgas) = if op == 0x56 {
                (1i32, -1i32, 9u32)
            } else {
                (2i32, -2i32, 11u32)
            };
            min_stack = min_stack.max(req - depth);
            depth += delta;
            max_growth = max_growth.max(depth);
            total_gas += jgas;
            op_count += 1;
            cur += 1;
            ends_with_static_jump = true;
            break;
        }
        let Some((op_gas, req, delta, step)) = raw_evm_fusible_op_spec(op) else {
            return Err(format!(
                "non-fusible opcode {op:#04x} at pc={cur} inside compiled block [{start_pc}..{end_pc})"
            ));
        };
        prev_push_dest = match op {
            0x60 => Some(usize::from(code.get(cur + 1).copied().unwrap_or(0))),
            0x61 => {
                let hi = usize::from(code.get(cur + 1).copied().unwrap_or(0));
                let lo = usize::from(code.get(cur + 2).copied().unwrap_or(0));
                Some((hi << 8) | lo)
            }
            _ => None,
        };
        min_stack = min_stack.max(req - depth);
        depth += delta;
        max_growth = max_growth.max(depth);
        total_gas += op_gas;
        op_count += 1;
        cur += step;
    }

    if cur != end_pc {
        return Err(format!(
            "block ended at pc={cur} != meta.end_pc={end_pc} (start_pc={start_pc})"
        ));
    }

    Ok(RawEvmBlockEnvelope {
        gas: u16::try_from(total_gas).map_err(|_| format!("gas overflow: {total_gas}"))?,
        min_stack: u8::try_from(min_stack)
            .map_err(|_| format!("min_stack out of u8 range: {min_stack}"))?,
        max_growth: u8::try_from(max_growth)
            .map_err(|_| format!("max_growth out of u8 range: {max_growth}"))?,
        op_count,
        ends_with_static_jump,
    })
}

/// Checks a single [`BasicBlockMeta`] against the independent raw-EVM envelope oracle.
/// Returns `Err` if `meta.gas`, `meta.min_stack`, `meta.max_growth`, or `meta.end_pc` deviates
/// by even 1 unit from the raw EVM specification (used by both positive proofs and planted
/// negative corruption self-tests!).
pub fn verify_block_meta_against_raw_evm(
    code: &[u8],
    quickening_boundaries: &[bool],
    jumpdest_boundaries: &[bool],
    start_pc: usize,
    meta: BasicBlockMeta,
) -> Result<RawEvmBlockEnvelope, String> {
    if !quickening_boundaries
        .get(start_pc)
        .copied()
        .unwrap_or(false)
    {
        return Err(format!(
            "compiled block at pc={start_pc} is not on an instruction boundary"
        ));
    }
    let env = reconstruct_raw_evm_block_envelope(
        code,
        jumpdest_boundaries,
        start_pc,
        meta.end_pc as usize,
    )?;
    if meta.gas != env.gas {
        return Err(format!(
            "block @{start_pc}: meta.gas={} != independent raw-EVM gas={}",
            meta.gas, env.gas
        ));
    }
    if meta.min_stack != env.min_stack {
        return Err(format!(
            "block @{start_pc}: meta.min_stack={} != independent raw-EVM min_stack={}",
            meta.min_stack, env.min_stack
        ));
    }
    if meta.max_growth != env.max_growth {
        return Err(format!(
            "block @{start_pc}: meta.max_growth={} != independent raw-EVM max_growth={}",
            meta.max_growth, env.max_growth
        ));
    }
    Ok(env)
}

/// Verifies BOTH structural quickening invariants (covering EVERY byte in `0..code.len()`,
/// including ordinary uncompiled instruction bytes) AND exact independent raw-EVM gas/stack
/// envelope soundness (`meta.gas == raw.gas`, `meta.min_stack == raw.min_stack`,
/// `meta.max_growth == raw.max_growth`) for every compiled block in `table`.
pub fn assert_bb_table_invariants(code: &[u8], table: &BasicBlockTable) {
    let quickened = table.quickened();
    assert_eq!(table.code_len(), code.len());
    assert_eq!(
        quickened.len(),
        code.len().saturating_add(BYTECODE_PADDING),
        "quickened buffer must include exact trailing BYTECODE_PADDING ({BYTECODE_PADDING}) zero bytes"
    );
    assert!(
        quickened[code.len()..].iter().all(|&b| b == 0),
        "trailing BYTECODE_PADDING bytes in quickened buffer must all be STOP (0x00)"
    );
    let quickening_boundaries = compute_quickening_boundaries(code);
    let jumpdest_boundaries = compute_jumpdest_boundaries(code);
    let mut compiled_blocks = 0usize;
    let mut pc = 0usize;
    while pc < code.len() {
        let q_boundary = quickening_boundaries[pc];
        if let Some(meta) = table.get(pc) {
            assert!(
                q_boundary,
                "compiled block at pc={pc} is inside immediate payload!"
            );
            assert_eq!(quickened[pc], FUSED_BLOCK_SENTINEL);
            let env = verify_block_meta_against_raw_evm(
                code,
                &quickening_boundaries,
                &jumpdest_boundaries,
                pc,
                meta,
            )
            .unwrap_or_else(|e| panic!("BB-IR envelope violation: {e}"));
            assert!(
                env.op_count >= 3,
                "compiled block @{pc} has < 3 ops ({})",
                env.op_count
            );
            compiled_blocks += 1;
            let span_end = (meta.end_pc as usize).min(code.len());
            for inner in (pc + 1)..span_end {
                assert!(
                    table.get(inner).is_none(),
                    "overlapping compiled block inside [{pc}..{span_end}) at inner pc={inner}"
                );
                assert_eq!(
                    quickened[inner], code[inner],
                    "interior byte at pc={inner} of compiled block @{pc} was mutated"
                );
            }
            pc = span_end;
        } else {
            if q_boundary && code[pc] == FUSED_BLOCK_SENTINEL {
                assert_eq!(
                    quickened[pc], QUICKENED_ESCAPE_SENTINEL,
                    "raw 0xEE at boundary pc={pc} was not escaped to 0xEF"
                );
            } else {
                // Covers BOTH ordinary uncompiled instruction bytes AND immediate payload bytes:
                // no non-block-start, non-escaped byte may ever be mutated in `quickened`!
                assert_eq!(
                    quickened[pc], code[pc],
                    "non-sentinel byte at pc={pc} was mutated in quickened buffer"
                );
            }
            pc += 1;
        }
    }
    assert!(
        compiled_blocks >= 1,
        "BasicBlockTable::analyze returned Some(...) with zero compiled blocks"
    );
}

// ===========================================================================
// Bounded Pure-Rust Kani Formal Proof Harnesses (`#[cfg(kani)]`)
// ===========================================================================
//
// Run on any host with `cargo-kani` installed:
//   make -C soundness kani
//
// Note (honoring P0.C2 — zero fake assembly stubs):
// - `crates/common/crypto/u256_div.rs::div_2by1` uses x86_64 inline `asm!("div ...")` when
//   `cfg(target_arch = "x86_64")`, which Kani/CBMC cannot symbolically execute without stubbing.
// - Therefore:
//   1. `proof_u256_mul_mod_bn254_barrett_exact` (100% pure-Rust division-free Barrett reduction)
//      and `proof_basic_block_analyze_envelope_soundness` (pure-Rust BB-IR analyzer + independent
//      raw-EVM envelope oracle; excluding constant-folded `0x04`/`0x06` only on x86_64) are
//      pure-Rust on ALL architectures including x86_64.
//   2. `proof_u256_div_rem_euclid_identity`, `proof_u256_add_mod_bounds_and_commutativity`, and
//      `proof_u256_mul_mod_general_exact` are enabled on non-x86_64 pure-Rust targets
//      (`#[cfg(not(target_arch = "x86_64"))]`, e.g. `aarch64`), while x86_64 native `asm!("div")`
//      is covered by the exhaustive boundary + seeded native differential suite in
//      `tests/bounded_arithmetic_proofs.rs`.
#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use ethrex_crypto::u256_div;

    fn any_u256() -> U256 {
        U256([kani::any(), kani::any(), kani::any(), kani::any()])
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[kani::proof]
    #[kani::unwind(262)]
    fn proof_u256_div_rem_euclid_identity() {
        let a = any_u256();
        let b = any_u256();
        let q = u256_div::div(a, b);
        let r = u256_div::rem(a, b);
        if b.is_zero() {
            assert_eq!(q, U256::zero());
            assert_eq!(r, U256::zero());
        } else {
            assert!(r < b);
            let qb = BigUint512::mul_u256(q, b);
            assert!(qb.high_u256().is_zero());
            let (reconstructed, carry) = qb.low_u256().overflowing_add(r);
            assert!(!carry);
            assert_eq!(reconstructed, a);
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[kani::proof]
    #[kani::unwind(262)]
    fn proof_u256_add_mod_bounds_and_commutativity() {
        let a = any_u256();
        let b = any_u256();
        let m = any_u256();
        let ab = u256_div::add_mod(a, b, m);
        let ba = u256_div::add_mod(b, a, m);
        assert_eq!(ab, ba);
        if m.is_zero() {
            assert_eq!(ab, U256::zero());
        } else {
            assert!(ab < m);
            assert_eq!(ab, ref_add_mod_256(a, b, m));
        }
    }

    #[kani::proof]
    #[kani::unwind(520)]
    fn proof_u256_mul_mod_bn254_barrett_exact() {
        let a = any_u256();
        let b = any_u256();
        let use_fq: bool = kani::any();
        let m = if use_fq { BN254_FQ } else { BN254_FR };
        let got = u256_div::mul_mod(a, b, m);
        let expected = ref_mul_mod_256(a, b, m);
        assert!(got < m);
        assert_eq!(got, expected);
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[kani::proof]
    #[kani::unwind(520)]
    fn proof_u256_mul_mod_general_exact() {
        let a = any_u256();
        let b = any_u256();
        let m = any_u256();
        let ab = u256_div::mul_mod(a, b, m);
        let ba = u256_div::mul_mod(b, a, m);
        assert_eq!(ab, ba);
        if m.is_zero() {
            assert_eq!(ab, U256::zero());
        } else {
            assert!(ab < m);
            assert_eq!(ab, ref_mul_mod_256(a, b, m));
        }
    }

    fn scalar_jumpdest_bitmap_8(code: &[u8; 8]) -> [u8; 1] {
        let mut bits = 0u8;
        let mut cursor = 0usize;
        while cursor < 8 {
            let op = code[cursor];
            if op == 0x5b {
                bits |= 1u8 << cursor;
            }
            cursor += if (0x60..=0x7f).contains(&op) {
                1 + usize::from(op - 0x5f)
            } else {
                1
            };
        }
        [bits]
    }

    fn analyze_scalar_8(code: &[u8; 8]) -> Option<BasicBlockTable> {
        let mut padded = [0u8; 8 + ethrex_common::types::BYTECODE_PADDING];
        let mut i = 0usize;
        while i < 8 {
            padded[i] = code[i];
            i += 1;
        }
        let jumpdests = scalar_jumpdest_bitmap_8(code);
        BasicBlockTable::analyze_padded_with_jumpdests(&padded, 8, &jumpdests)
    }

    #[kani::proof]
    #[kani::unwind(48)]
    fn proof_basic_block_analyze_envelope_soundness() {
        // Non-vacuous concrete compilation witness: 8-byte pure ALU block must compile & pass.
        // Uses `analyze_scalar_8` (calling `BasicBlockTable::analyze_padded_with_jumpdests` with
        // a scalar jumpdest bitmap) so CBMC stays strictly bounded without entering SIMD
        // `Walks::new`'s 128-element array initialization loop on SSSE3/NEON targets.
        let witness = [0x60u8, 1, 0x60, 2, 0x01, 0x60, 3, 0x01];
        let witness_tbl = analyze_scalar_8(&witness).expect("witness must compile");
        assert_bb_table_invariants(&witness, &witness_tbl);

        let code: [u8; 8] = kani::any();
        #[cfg(target_arch = "x86_64")]
        {
            // Constant-folding DIV (0x04) / MOD (0x06) invokes x86_64 inline `asm!("div")` in
            // `u256_div::div_2by1`; exclude `0x04`/`0x06` ONLY at decoded instruction boundaries
            // (preserving valid PUSH immediate payloads and jump targets like `PUSH1 0x04; JUMP`!).
            let mut cursor = 0usize;
            while cursor < 8 {
                let op = code[cursor];
                kani::assume(op != 0x04 && op != 0x06);
                cursor += if (0x60..=0x7f).contains(&op) {
                    1 + usize::from(op - 0x5f)
                } else if matches!(op, 0xe6..=0xe8) && cursor + 1 < 8 && code[cursor + 1] != 0x5b {
                    2
                } else {
                    1
                };
            }
        }
        if let Some(table) = analyze_scalar_8(&code) {
            assert_bb_table_invariants(&code, &table);
        }
    }
}
