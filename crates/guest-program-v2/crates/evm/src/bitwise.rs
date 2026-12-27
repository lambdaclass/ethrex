//! SHL, SHR, SAR and BYTE on stack words (`vm/instructions/bitwise.py`). Each is inlined into
//! its interpreter arm and reads its operands through references to their stack slots: a word
//! passed by value to an out-of-line call is first copied to the native stack, which ZisK runs
//! as a DMA call. On ZisK, SHL, SHR, SAR and BYTE run as ZisK 1.4.0's inline zkvmcalls instead
//! (`arith::zkvmcall`), written over the result's slot, but for the DUP2 SAR pair's cycle, where
//! SAR's zkvmcall costs more than this form in line.

use crate::interpreter::Word;

#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
pub(crate) use host_arm::{byte_into, sar_into, shl_into, shr_into};
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
pub(crate) use zisk_arm::{byte_into, sar_into, shl_into, shr_into};

/// SHL, SHR, SAR and BYTE written over `out`, which may be either operand, on the Rust forms
/// below.
#[cfg_attr(all(target_os = "zkvm", target_vendor = "zisk"), allow(dead_code))]
mod host_arm {
    use super::*;

    /// # Safety
    ///
    /// `shift` and `value` are readable and `out` writable for one word.
    #[inline(always)]
    pub(crate) unsafe fn shl_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = shl(&*shift, &*value) };
    }

    /// # Safety
    ///
    /// As [`shl_into`].
    #[inline(always)]
    pub(crate) unsafe fn shr_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = shr(&*shift, &*value) };
    }

    /// # Safety
    ///
    /// As [`shl_into`].
    #[inline(always)]
    pub(crate) unsafe fn sar_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = sar(&*shift, &*value) };
    }

    /// # Safety
    ///
    /// As [`shl_into`], with `index` in place of `shift`.
    #[inline(always)]
    pub(crate) unsafe fn byte_into(index: *const Word, word: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = byte(&*index, &*word) };
    }
}

/// The same on the zkvmcalls, each of which reads both operands before it writes `out`.
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod zisk_arm {
    use super::Word;
    use crate::arith::zkvmcall;

    /// # Safety
    ///
    /// `shift` and `value` are readable and `out` writable for one word.
    #[inline(always)]
    pub(crate) unsafe fn shl_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::shl(shift, value, out) };
    }

    /// # Safety
    ///
    /// As [`shl_into`].
    #[inline(always)]
    pub(crate) unsafe fn shr_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::shr(shift, value, out) };
    }

    /// # Safety
    ///
    /// As [`shl_into`].
    #[inline(always)]
    pub(crate) unsafe fn sar_into(shift: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::sar(shift, value, out) };
    }

    /// # Safety
    ///
    /// As [`shl_into`], with `index` in place of `shift`.
    #[inline(always)]
    pub(crate) unsafe fn byte_into(index: *const Word, word: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::byte(index, word, out) };
    }
}

/// The word's value when it is below `bound`.
#[inline(always)]
fn below(word: &Word, bound: u64) -> Option<u64> {
    let [low, a, b, c] = *word;
    if a | b | c == 0 && low < bound {
        Some(low)
    } else {
        None
    }
}

/// SHL: zero for a shift of 256 or more.
#[cfg_attr(all(target_os = "zkvm", target_vendor = "zisk"), allow(dead_code))]
#[inline(always)]
pub(crate) fn shl(shift: &Word, value: &Word) -> Word {
    let Some(shift) = below(shift, 256) else {
        return [0; 4];
    };
    let bits = (shift % 64) as u32;
    // The carry from the lower limb in two shifts, so a whole-limb shift (`bits` 0) carries
    // nothing: a single shift by `64 - bits` would be a shift by 64.
    let shifted = |high: u64, low: u64| (high << bits) | ((low >> 1) >> (63 - bits));
    let [v0, v1, v2, v3] = *value;
    let bottom = v0 << bits;
    match shift / 64 {
        0 => [bottom, shifted(v1, v0), shifted(v2, v1), shifted(v3, v2)],
        1 => [0, bottom, shifted(v1, v0), shifted(v2, v1)],
        2 => [0, 0, bottom, shifted(v1, v0)],
        _ => [0, 0, 0, bottom],
    }
}

/// SHR: zero for a shift of 256 or more.
#[cfg_attr(all(target_os = "zkvm", target_vendor = "zisk"), allow(dead_code))]
#[inline(always)]
pub(crate) fn shr(shift: &Word, value: &Word) -> Word {
    shift_right::<false>(shift, value)
}

/// SAR: copies of the sign bit shift in, so a shift of 256 or more leaves 0 or all ones.
#[inline(always)]
pub(crate) fn sar(shift: &Word, value: &Word) -> Word {
    shift_right::<true>(shift, value)
}

#[inline(always)]
fn shift_right<const SIGNED: bool>(shift: &Word, value: &Word) -> Word {
    let [v0, v1, v2, v3] = *value;
    let fill = if SIGNED {
        ((v3 as i64) >> 63) as u64
    } else {
        0
    };
    let Some(shift) = below(shift, 256) else {
        return [fill; 4];
    };
    let bits = (shift % 64) as u32;
    // Two shifts for the carry, as in `shl`.
    let shifted = |low: u64, high: u64| (low >> bits) | ((high << 1) << (63 - bits));
    let top = if SIGNED {
        ((v3 as i64) >> bits) as u64
    } else {
        v3 >> bits
    };
    match shift / 64 {
        0 => [shifted(v0, v1), shifted(v1, v2), shifted(v2, v3), top],
        1 => [shifted(v1, v2), shifted(v2, v3), top, fill],
        2 => [shifted(v2, v3), top, fill, fill],
        _ => [top, fill, fill, fill],
    }
}

/// BYTE: byte `index` counted from the most significant; zero for an index over 31.
#[cfg_attr(all(target_os = "zkvm", target_vendor = "zisk"), allow(dead_code))]
#[inline(always)]
pub(crate) fn byte(index: &Word, word: &Word) -> Word {
    let Some(index) = below(index, 32) else {
        return [0; 4];
    };
    let from_low = 31 - index;
    // One limb read from the slot; indexing a copy of the word would copy all of it first.
    let limb = word.get((from_low / 8) as usize).copied().unwrap_or(0);
    [(limb >> (from_low % 8 * 8)) & 0xff, 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use primitives::U256;

    const MAX: Word = [u64::MAX; 4];
    const MIN: Word = [0, 0, 0, 1 << 63];

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Both signs, every byte distinct, the top bit set in each byte, and the extremes.
    fn values() -> Vec<Word> {
        let distinct = [
            0x0807_0605_0403_0201,
            0x100f_0e0d_0c0b_0a09,
            0x1817_1615_1413_1211,
            0x201f_1e1d_1c1b_1a19,
        ];
        let mut values = vec![
            [0; 4],
            [1, 0, 0, 0],
            [1 << 63, 0, 0, 0],
            [0, 1, 0, 0],
            [0, 0, 1 << 63, 0],
            MIN,
            [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1],
            MAX,
            distinct,
            distinct.map(|limb| limb | 0x8080_8080_8080_8080),
            distinct.map(|limb| !limb),
            [0x8000_0000_0000_0001, 0, 0, 0x8000_0000_0000_0001],
            [0x7f7f_7f7f_7f7f_7f7f; 4],
        ];
        values.extend(
            values
                .clone()
                .iter()
                .map(|value| value.map(|limb| limb.rotate_left(29))),
        );
        values
    }

    /// Every amount up to 300, then amounts whose high limbs are not zero.
    fn amounts() -> Vec<Word> {
        let mut amounts: Vec<Word> = (0..=300).map(|low| [low, 0, 0, 0]).collect();
        for low in [0, 1, 31, 32, 63, 64, 255, 256, u64::MAX] {
            for [a, b, c] in [
                [1, 0, 0],
                [0, 1, 0],
                [0, 0, 1],
                [0, 0, 1 << 63],
                [u64::MAX; 3],
            ] {
                amounts.push([low, a, b, c]);
            }
        }
        amounts.push([u64::MAX, 0, 0, 0]);
        amounts.push([1 << 32, 0, 0, 0]);
        amounts
    }

    fn matches_u256(amount: &Word, value: &Word) {
        let (n, x) = (U256(*amount), U256(*value));
        let case = format!("{amount:x?} {value:x?}");
        assert_eq!(shl(amount, value), x.shift_left(n).0, "shl {case}");
        assert_eq!(shr(amount, value), x.shift_right(n).0, "shr {case}");
        assert_eq!(
            sar(amount, value),
            x.arithmetic_shift_right(n).0,
            "sar {case}"
        );
        assert_eq!(byte(amount, value), x.byte_at(n).0, "byte {case}");
    }

    #[test]
    fn boundary_operands_match_u256() {
        let values = values();
        for amount in amounts() {
            for value in &values {
                matches_u256(&amount, value);
            }
        }
    }

    #[test]
    fn random_operands_match_u256() {
        let mut state = 0x5a5_u64;
        for _ in 0..200_000 {
            let value = [
                next(&mut state),
                next(&mut state),
                next(&mut state),
                next(&mut state),
            ];
            let amount = match next(&mut state) % 4 {
                0 => [next(&mut state) % 300, 0, 0, 0],
                1 => [next(&mut state) % 40, 0, 0, 0],
                2 => [next(&mut state), 0, 0, 0],
                _ => [
                    next(&mut state) % 300,
                    next(&mut state),
                    next(&mut state),
                    next(&mut state),
                ],
            };
            matches_u256(&amount, &value);
        }
    }

    /// Both arms of SHL, SHR, SAR and BYTE give the plain forms' results written to a third word,
    /// over the value (the interpreter's slot) or over the amount.
    #[test]
    fn in_place_forms_match_over_either_operand() {
        type Into = unsafe fn(*const Word, *const Word, *mut Word);
        type Plain = fn(&Word, &Word) -> Word;
        let forms: [(Into, Into, Plain); 4] = [
            (zisk_arm::shl_into, host_arm::shl_into, shl),
            (zisk_arm::shr_into, host_arm::shr_into, shr),
            (zisk_arm::sar_into, host_arm::sar_into, sar),
            (zisk_arm::byte_into, host_arm::byte_into, byte),
        ];
        let values = values();
        for amount in amounts() {
            for value in &values {
                for (zisk, host, plain) in forms {
                    let expected = plain(&amount, value);
                    for into in [zisk, host] {
                        let mut separate = [0; 4];
                        let (mut over_value, mut over_amount) = (*value, amount);
                        let (value_slot, amount_slot) = (&raw mut over_value, &raw mut over_amount);
                        // SAFETY: live words; each form reads both operands before it writes.
                        unsafe {
                            into(&amount, value, &mut separate);
                            into(&amount, value_slot, value_slot);
                            into(amount_slot, value, amount_slot);
                        }
                        assert_eq!(
                            [separate, over_value, over_amount],
                            [expected; 3],
                            "{amount:x?} {value:x?}"
                        );
                    }
                }
            }
        }
    }

    /// The word whose bits `from..256` are set.
    fn ones_from(from: u32) -> Word {
        let mut word = [0; 4];
        for bit in from..256 {
            word[(bit / 64) as usize] |= 1 << (bit % 64);
        }
        word
    }

    #[test]
    fn shifts_fill_with_zeros_or_the_sign_bit() {
        // `bitwise.py`: SAR gives `signed_value >> shift` below 256, else 0 or MAX_VALUE; SHL
        // and SHR give zero from 256 on.
        for shift in 0..256u32 {
            let amount = [u64::from(shift), 0, 0, 0];
            assert_eq!(sar(&amount, &MIN), ones_from(255 - shift), "{shift}");
            assert_eq!(sar(&amount, &MAX), MAX, "{shift}");
            assert_eq!(
                shr(&amount, &MAX),
                ones_from(256 - shift).map(|limb| !limb),
                "{shift}"
            );
            assert_eq!(shl(&amount, &MAX), ones_from(shift), "{shift}");
        }
        for amount in [
            [256, 0, 0, 0],
            [257, 0, 0, 0],
            [u64::MAX, 0, 0, 0],
            [0, 1, 0, 0],
            MAX,
        ] {
            assert_eq!(sar(&amount, &MIN), MAX, "{amount:x?}");
            assert_eq!(sar(&amount, &[1, 0, 0, 0]), [0; 4], "{amount:x?}");
            assert_eq!(
                sar(&amount, &[0, 0, 0, u64::MAX >> 1]),
                [0; 4],
                "{amount:x?}"
            );
            assert_eq!(shr(&amount, &MAX), [0; 4], "{amount:x?}");
            assert_eq!(shl(&amount, &MAX), [0; 4], "{amount:x?}");
        }
    }
}
