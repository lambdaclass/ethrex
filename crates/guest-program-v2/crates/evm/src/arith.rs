//! The 256-bit arithmetic opcodes that ZisK accelerates: MUL, ADDMOD, MULMOD, SIGNEXTEND and
//! SGT, and with the `add256-inplace` feature ADD and SUB, through ZisK 1.4.0's inline
//! zkvmcalls, written in place over the stack slot their result goes to (as are `bitwise`'s SHL,
//! SHR and BYTE); EXP on the `arith256` syscall; DIV and SDIV on the division hint behind a
//! zero-divisor check, also in place; MOD and SMOD on `arith256_mod` as `(a * 1 + 0) mod b`,
//! fired in line on a static block, also in place. The host arm is `primitives::U256` on plain
//! limbs.
//!
//! The ZisK arm also compiles on the host under `cfg(test)`, against models of the syscalls,
//! so a test can check that both arms agree.
//!
//! Division is the one hint: the guest asks the executor for the quotient and remainder
//! (`FCALL_UINT256_DIV`, the fcall ziskos's `div_rem256_c` makes, with the same words in and
//! out), and uses them only after `check_division`: `q * b + r == a` through `arith256` with a
//! zero high half, so a product that wraps past 2^256 fails too, and `r < b`. A failed check
//! halts through `assert!`.

use primitives::U256;

use crate::interpreter::Word;

#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
pub use host_arm::{
    add_mod_into, div_into, exp, mul_into, mul_mod_into, rem_into, sign_extend_into,
    signed_div_in_place, signed_greater_into, signed_rem_in_place,
};
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
pub use zisk_arm::{
    add_mod_into, div_into, exp, mul_into, mul_mod_into, rem_into, sign_extend_into,
    signed_div_in_place, signed_greater_into, signed_rem_in_place,
};

#[cfg(all(
    feature = "add256-inplace",
    not(all(target_os = "zkvm", target_vendor = "zisk"))
))]
pub use host_arm::{add_sub_in_place, add_sub_into};
#[cfg(all(feature = "add256-inplace", target_os = "zkvm", target_vendor = "zisk"))]
pub use zisk_arm::{add_sub_in_place, add_sub_into};

const ZERO: Word = [0; 4];
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
const ONE: Word = [1, 0, 0, 0];

fn is_zero(word: &Word) -> bool {
    let [a, b, c, d] = *word;
    a | b | c | d == 0
}

/// Limb by limb, where `==` on two words is a DMA memcmp on ZisK.
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
fn is_one(word: &Word) -> bool {
    let [a, b, c, d] = *word;
    a == 1 && b | c | d == 0
}

/// Quotient and remainder where no division syscall is needed: operands of one limb, which
/// divide natively, where ziskos's hinted division pays an arith256 to check its hint, and a
/// zero divisor, which ziskos would panic on and which gives zero for both. `None` otherwise.
#[inline(always)]
pub fn div_rem_native(a: &Word, b: &Word) -> Option<(Word, Word)> {
    if let ([dividend, 0, 0, 0], [divisor @ 1..=u64::MAX, 0, 0, 0]) = (*a, *b) {
        return Some(([dividend / divisor, 0, 0, 0], [dividend % divisor, 0, 0, 0]));
    }
    if is_zero(b) {
        return Some((ZERO, ZERO));
    }
    None
}

#[cfg(test)]
fn signed_div(dividend: &Word, divisor: &Word) -> Word {
    let (mut dividend, mut result) = (*dividend, *divisor);
    // SAFETY: two live words.
    unsafe { signed_div_in_place(&mut dividend, &mut result) };
    result
}

#[cfg(test)]
fn signed_rem(dividend: &Word, divisor: &Word) -> Word {
    let (mut dividend, mut result) = (*dividend, *divisor);
    // SAFETY: two live words.
    unsafe { signed_rem_in_place(&mut dividend, &mut result) };
    result
}

fn is_negative(word: &Word) -> bool {
    word[3] >> 63 == 1
}

fn magnitude(word: &Word) -> Word {
    if is_negative(word) {
        U256(*word).wrapping_neg().0
    } else {
        *word
    }
}

#[cfg_attr(all(target_os = "zkvm", target_vendor = "zisk"), allow(dead_code))]
mod host_arm {
    use super::*;

    pub fn mul(a: &Word, b: &Word) -> Word {
        U256(*a).wrapping_mul(U256(*b)).0
    }

    pub fn add_mod(a: &Word, b: &Word, modulus: &Word) -> Word {
        U256(*a).add_mod(U256(*b), U256(*modulus)).0
    }

    pub fn mul_mod(a: &Word, b: &Word, modulus: &Word) -> Word {
        U256(*a).mul_mod(U256(*b), U256(*modulus)).0
    }

    /// `*out = a * b`; `out` may be `a` or `b`.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one word.
    pub unsafe fn mul_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = mul(&*a, &*b) };
    }

    /// `*out = (a + b) mod modulus`, 0 for a zero modulus; `out` may be any operand.
    ///
    /// # Safety
    ///
    /// As [`mul_into`], with `modulus` readable too.
    pub unsafe fn add_mod_into(
        a: *const Word,
        b: *const Word,
        modulus: *const Word,
        out: *mut Word,
    ) {
        // SAFETY: guaranteed by the caller; every operand is read before `out` is written.
        unsafe { *out = add_mod(&*a, &*b, &*modulus) };
    }

    /// `*out = (a * b) mod modulus`, 0 for a zero modulus; `out` may be any operand.
    ///
    /// # Safety
    ///
    /// As [`add_mod_into`].
    pub unsafe fn mul_mod_into(
        a: *const Word,
        b: *const Word,
        modulus: *const Word,
        out: *mut Word,
    ) {
        // SAFETY: guaranteed by the caller; every operand is read before `out` is written.
        unsafe { *out = mul_mod(&*a, &*b, &*modulus) };
    }

    /// `*out` = SIGNEXTEND of `value` from byte `byte_index`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// As [`mul_into`].
    pub unsafe fn sign_extend_into(byte_index: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = U256(*value).sign_extend(U256(*byte_index)).0 };
    }

    /// `*out` = 1 when `a > b` as two's complement words, else 0; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// As [`mul_into`].
    pub unsafe fn signed_greater_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = [u64::from(U256(*a).signed_cmp(&U256(*b)).is_gt()), 0, 0, 0] };
    }

    /// Quotient and remainder, both zero for a zero divisor.
    pub fn div_rem(a: &Word, b: &Word) -> (Word, Word) {
        let (quotient, remainder) = U256(*a).div_rem(U256(*b));
        (quotient.0, remainder.0)
    }

    /// `*out = a mod b`, 0 for a zero `b`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// As [`mul_into`].
    pub unsafe fn rem_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = div_rem(&*a, &*b).1 };
    }

    /// SMOD in place: `*divisor_out` = the remainder of the magnitudes with the dividend's
    /// sign, 0 for a zero divisor (`vm/instructions/arithmetic.py:smod`). The dividend's word
    /// may be overwritten.
    ///
    /// # Safety
    ///
    /// `dividend` and `divisor_out` are readable and writable for one word.
    pub unsafe fn signed_rem_in_place(dividend: *mut Word, divisor_out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        let (dividend, divisor) = unsafe { (*dividend, *divisor_out) };
        let remainder = div_rem(&magnitude(&dividend), &magnitude(&divisor)).1;
        let result = if is_negative(&dividend) {
            U256(remainder).wrapping_neg()
        } else {
            U256(remainder)
        };
        // SAFETY: guaranteed by the caller.
        unsafe { *divisor_out = result.0 };
    }

    /// `*out = a / b`, 0 for a zero `b`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// As [`mul_into`].
    pub unsafe fn div_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        unsafe { *out = div_rem(&*a, &*b).0 };
    }

    /// SDIV in place: `*divisor_out` = the quotient of the magnitudes, negated when the signs
    /// differ; 0 for a zero divisor, and -2^255 / -1 wraps to -2^255 on its own
    /// (`vm/instructions/arithmetic.py:sdiv`). The dividend's word may be overwritten.
    ///
    /// # Safety
    ///
    /// `dividend` and `divisor_out` are readable and writable for one word.
    pub unsafe fn signed_div_in_place(dividend: *mut Word, divisor_out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        let (dividend, divisor) = unsafe { (*dividend, *divisor_out) };
        let quotient = div_rem(&magnitude(&dividend), &magnitude(&divisor)).0;
        let result = if is_negative(&dividend) != is_negative(&divisor) {
            U256(quotient).wrapping_neg()
        } else {
            U256(quotient)
        };
        // SAFETY: guaranteed by the caller.
        unsafe { *divisor_out = result.0 };
    }

    pub fn exp(base: &Word, exponent: &Word) -> Word {
        U256(*base).wrapping_pow(U256(*exponent)).0
    }

    /// `*b_out = *a + *b_out`, or `*a - *b_out` when `sub`, the operand order of ADD and SUB
    /// with `a` on top.
    ///
    /// # Safety
    ///
    /// `a` is readable and `b_out` readable and writable for one word.
    #[cfg(any(test, feature = "add256-inplace"))]
    pub unsafe fn add_sub_in_place(a: *const Word, b_out: *mut Word, sub: bool) {
        // SAFETY: guaranteed by the caller.
        let (a, b) = unsafe { (U256(*a), U256(*b_out)) };
        let result = if sub {
            a.wrapping_sub(b)
        } else {
            a.wrapping_add(b)
        };
        // SAFETY: guaranteed by the caller.
        unsafe { *b_out = result.0 };
    }

    /// `*out = *a + *b`, or `*a - *b` when `sub`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one word.
    #[cfg(any(test, feature = "add256-inplace"))]
    pub unsafe fn add_sub_into(a: *const Word, b: *const Word, out: *mut Word, sub: bool) {
        // SAFETY: guaranteed by the caller; both are read before `out` is written.
        let (a, b) = unsafe { (U256(*a), U256(*b)) };
        let result = if sub {
            a.wrapping_sub(b)
        } else {
            a.wrapping_add(b)
        };
        // SAFETY: guaranteed by the caller.
        unsafe { *out = result.0 };
    }
}

/// The parameter blocks of ziskos's syscalls (`syscalls/{add256,arith256,arith256_mod}.rs`),
/// with pointers in place of its references. Each block and every word it points to must be
/// 8-aligned; a `Word` is.
#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod params {
    use super::Word;

    #[repr(C)]
    pub struct Add256 {
        pub a: *const Word,
        pub b: *const Word,
        pub cin: u64,
        pub c: *mut Word,
    }

    /// `a * b + c = dh | dl`.
    #[repr(C)]
    pub struct Arith256 {
        pub a: *const Word,
        pub b: *const Word,
        pub c: *const Word,
        pub dl: *mut Word,
        pub dh: *mut Word,
    }

    /// `d = (a * b + c) mod module`; `module` must not be zero.
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
    #[repr(C)]
    pub struct Arith256Mod {
        pub a: *const Word,
        pub b: *const Word,
        pub c: *const Word,
        pub module: *const Word,
        pub d: *mut Word,
    }
}

/// ziskos's C symbols, linked by `bin/zisk`, MOD's `arith256_mod` fired in line, and the
/// division hint asked in line.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    use core::cell::UnsafeCell;

    use super::{ONE, Word, ZERO, params};

    unsafe extern "C" {
        #[cfg_attr(not(feature = "add256-inplace"), allow(dead_code))]
        pub fn syscall_add256(params: *mut params::Add256) -> u64;
        pub fn syscall_arith256(params: *mut params::Arith256);
    }

    struct Static<T>(UnsafeCell<T>);
    // SAFETY: the guest runs on one thread, and only `reduce` and `division_hint` touch these.
    unsafe impl<T> Sync for Static<T> {}

    /// `reduce`'s block, `(a * 1 + 0) mod module` with `b` and `c` preset, as ZisK's own
    /// `zkvm_u256_le_mod` keeps its block (`ziskasm/zisklib/zkvm/u256_le.zisk`).
    static REDUCE: Static<params::Arith256Mod> = Static(UnsafeCell::new(params::Arith256Mod {
        a: core::ptr::null(),
        b: &ONE,
        c: &ZERO,
        module: core::ptr::null(),
        d: core::ptr::null_mut(),
    }));

    /// `*d = a mod module` on `arith256_mod` (`SYSCALL_ARITH256_MOD_ID`, 0x802), fired in line
    /// on a static block: three pointer stores and no call, so a threaded handler saves no
    /// registers around it. The precompile reads every operand before it writes, so `d` may be
    /// `a` or `module`, as for `zkvm_u256_le_mulmod`, which hands it the caller's pointers.
    ///
    /// # Safety
    ///
    /// `a` and `module` are readable and `d` writable for one 8-aligned word, and `module` is
    /// not zero.
    #[inline(always)]
    pub unsafe fn reduce(a: *const Word, module: *const Word, d: *mut Word) {
        // SAFETY: `REDUCE_ADDRESS` is a live static holding `REDUCE`'s address.
        let block = unsafe { core::ptr::read_volatile(&raw const REDUCE_ADDRESS.0) };
        // SAFETY: `block` is the live static, which nothing else holds a reference to; the
        // precompile reads the block and the words it points to, and writes `d` only.
        unsafe {
            (*block).a = a;
            (*block).module = module;
            (*block).d = d;
            core::arch::asm!(
                "csrs 0x802, {block}",
                block = in(reg) block,
                options(nostack, preserves_flags),
            );
        }
    }

    /// The division hint's block: the quotient and remainder, as its one input copy writes them,
    /// then the low and high halves of `q * b + r`, and `arith256`'s parameters for that product,
    /// all preset but `b`, as ZisK's own `zkvm_u256_le_div` keeps its block
    /// (`ziskasm/zisklib/zkvm/u256_le.zisk`).
    #[repr(C)]
    struct Hint {
        words: [Word; 4],
        product: params::Arith256,
    }

    static HINT: Static<Hint> = Static(UnsafeCell::new(Hint {
        words: [ZERO; 4],
        product: params::Arith256 {
            a: HINT.0.get().cast::<Word>().cast_const(),
            b: core::ptr::null(),
            c: HINT.0.get().cast::<Word>().wrapping_add(1).cast_const(),
            dl: HINT.0.get().cast::<Word>().wrapping_add(2),
            dh: HINT.0.get().cast::<Word>().wrapping_add(3),
        },
    }));

    /// `HINT`'s address, read with a load. Formed in place, it is a pc-relative `auipc` and
    /// `addi` pair whose `add` ZisK prices by where the code happens to sit: free when the
    /// `auipc`'s pc is 8-aligned (1.4.0's free-add window over the statics), 12 otherwise, so a
    /// change anywhere that moved DIV's and SDIV's handlers by 4 bytes moved their cost. The
    /// load costs the same wherever the code sits, and the product's block is then a fixed
    /// offset from it.
    struct Address<T>(*mut T);
    // SAFETY: a constant address, only read.
    unsafe impl<T> Sync for Address<T> {}
    static HINT_ADDRESS: Address<Hint> = Address(HINT.0.get());
    /// `REDUCE`'s address, read with a load for the same reason as [`HINT_ADDRESS`].
    static REDUCE_ADDRESS: Address<params::Arith256Mod> = Address(REDUCE.0.get());

    /// Asks the executor for `a / b` and `a % b` (`FCALL_UINT256_DIV`, 19, with `a` and `b` as
    /// its two 4-word parameters), copies the answer's 8 words into `HINT` with one 64-byte
    /// input copy, and fires its product block: in a hints stream, the fcall's words and then
    /// `arith256`'s, as ziskos's `div_rem256_c` reads them. Nothing here is checked; the caller
    /// checks the four words before it uses any (`check_division`).
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable, 8-aligned words, and `b` is not zero.
    #[inline(always)]
    pub unsafe fn division_hint(a: *const Word, b: *const Word) -> *const [Word; 4] {
        // SAFETY: `HINT_ADDRESS` is a live static holding `HINT`'s address.
        let block = unsafe { core::ptr::read_volatile(&raw const HINT_ADDRESS.0) };
        let words = block.cast::<[Word; 4]>();
        // SAFETY: `block` is `HINT`'s address, so the field is in bounds.
        let product = unsafe { &raw mut (*block).product };
        // SAFETY: the static is live and nothing else holds a reference to it; the fcall reads
        // `a` and `b`, the input copy writes the block's first 64 bytes, and `arith256` reads its
        // parameters, the quotient, `b` and the remainder and writes the two halves.
        unsafe {
            (*product).b = b;
            core::arch::asm!(
                "csrs 0x8f2, {a}",
                "csrs 0x8f2, {b}",
                "csrwi 0x8c0, 19",
                "csrs 0x815, {words}",
                "addi x0, {words}, 64",
                "csrs 0x801, {product}",
                a = in(reg) a,
                b = in(reg) b,
                words = in(reg) words,
                product = in(reg) product,
                options(nostack, preserves_flags),
            );
        }
        words
    }
}

/// What the syscalls compute, so the ZisK arm runs on the host in tests.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use core::cell::{Cell, UnsafeCell};

    use super::{Word, ZERO, params};
    use primitives::U256;

    pub unsafe fn syscall_add256(params: *mut params::Add256) -> u64 {
        // SAFETY: the caller passes a valid parameter block.
        let params = unsafe { &*params };
        let (a, b) = unsafe { (U256(*params.a), U256(*params.b)) };
        let (sum, carry_ab) = a.overflowing_add(b);
        let (sum, carry_in) = sum.overflowing_add(U256::from_u64(params.cin));
        unsafe { *params.c = sum.0 };
        u64::from(carry_ab | carry_in)
    }

    pub unsafe fn syscall_arith256(params: *mut params::Arith256) {
        // SAFETY: the caller passes a valid parameter block.
        let params = unsafe { &*params };
        let (low, high) = unsafe { arith256(&*params.a, &*params.b, &*params.c) };
        unsafe {
            *params.dl = low;
            *params.dh = high;
        }
    }

    /// `arith256_mod` on `reduce`'s block: `(a * 1 + 0) mod module`, every operand read before
    /// `d` is written.
    pub unsafe fn reduce(a: *const Word, module: *const Word, d: *mut Word) {
        // SAFETY: the caller passes valid words.
        let (a, modulus) = unsafe { (U256(*a), U256(*module)) };
        assert!(!modulus.is_zero(), "arith256_mod with a zero module");
        let product = a.mul_mod(U256::ONE, modulus);
        unsafe { *d = product.add_mod(U256::ZERO, modulus).0 };
    }

    /// How the division hint lies: each answer is wrong, and the check must halt on it.
    #[derive(Clone, Copy, Debug)]
    pub enum Lie {
        /// The quotient one too large.
        Quotient,
        /// The remainder one too large.
        Remainder,
        /// `q - 1` and `r + b`: `q * b + r = a` still holds, `r < b` does not.
        RemainderNotBelow,
        /// `q + 2^256 / 2^k` for a divisor that is a multiple of `2^k`: `q * b` gains 2^256, so
        /// the low half still equals `a` and only the high half shows it.
        Wraps,
        /// An answer of 4 words instead of 8: the copy's second half is not a remainder.
        Short,
        /// An answer with a length word in front: every word the copy reads is one place late.
        Shifted,
    }

    thread_local! {
        pub static LIE: Cell<Option<Lie>> = const { Cell::new(None) };
        static DIVISION: UnsafeCell<[Word; 4]> = const { UnsafeCell::new([ZERO; 4]) };
    }

    /// The executor's answer to `FCALL_UINT256_DIV` as the guest's copy reads it, honest unless
    /// `LIE` says otherwise, and `arith256` of it, as the guest's `division_hint` leaves them.
    pub unsafe fn division_hint(a: *const Word, b: *const Word) -> *const [Word; 4] {
        // SAFETY: the caller passes valid words.
        let (a, b) = unsafe { (*a, *b) };
        assert!(b != ZERO, "the division hint asked for a zero divisor");
        let (quotient, remainder) = U256(a).div_rem(U256(b));
        let (quotient, remainder) = match LIE.with(Cell::get) {
            None => (quotient, remainder),
            Some(Lie::Quotient) => (quotient.wrapping_add(U256::ONE), remainder),
            Some(Lie::Remainder) => (quotient, remainder.wrapping_add(U256::ONE)),
            Some(Lie::RemainderNotBelow) => (
                quotient.wrapping_sub(U256::ONE),
                remainder.wrapping_add(U256(b)),
            ),
            Some(Lie::Wraps) => {
                let (limb, low_bits) = (0..4)
                    .find(|&limb| b[limb] != 0)
                    .map(|limb| (limb as u64, u64::from(b[limb].trailing_zeros())))
                    .unwrap_or((4, 0));
                let zeros = 64 * limb + low_bits;
                assert!(zeros > 0, "a wrapping quotient needs an even divisor");
                let step = U256::ONE.shift_left(U256::from_u64(256 - zeros));
                (quotient.wrapping_add(step), remainder)
            }
            Some(Lie::Short) => (quotient, U256::ZERO),
            Some(Lie::Shifted) => {
                let [q0, q1, q2, q3] = quotient.0;
                let [r0, r1, r2, _] = remainder.0;
                (U256([8, q0, q1, q2]), U256([q3, r0, r1, r2]))
            }
        };
        let (low, high) = arith256(&quotient.0, &b, &remainder.0);
        DIVISION.with(|words| {
            // SAFETY: this thread's own words, which no reference outlives.
            unsafe { *words.get() = [quotient.0, remainder.0, low, high] };
            words.get().cast_const()
        })
    }

    /// `check_division` on a quotient and remainder given as values, with `arith256`'s product
    /// computed here.
    pub fn checked_division(a: &Word, b: &Word, hint: (Word, Word)) -> (Word, Word) {
        let (quotient, remainder) = hint;
        let (low, high) = arith256(&quotient, b, &remainder);
        super::zisk_arm::check_division(a, b, &remainder, &low, &high);
        (quotient, remainder)
    }

    /// `a * b + c` over 512 bits, as low and high halves.
    pub fn arith256(a: &Word, b: &Word, c: &Word) -> (Word, Word) {
        let mut wide = [0u64; 8];
        wide[..4].copy_from_slice(c);
        for (i, &x) in a.iter().enumerate() {
            let mut carry = 0u128;
            for (j, &y) in b.iter().enumerate() {
                let t = u128::from(x) * u128::from(y) + u128::from(wide[i + j]) + carry;
                wide[i + j] = t as u64;
                carry = t >> 64;
            }
            let mut k = i + 4;
            while carry != 0 && k < 8 {
                let t = u128::from(wide[k]) + carry;
                wide[k] = t as u64;
                carry = t >> 64;
                k += 1;
            }
        }
        let mut low = [0u64; 4];
        let mut high = [0u64; 4];
        low.copy_from_slice(&wide[..4]);
        high.copy_from_slice(&wide[4..]);
        (low, high)
    }
}

/// ZisK 1.4.0's inline zkvmcalls of its little-endian U256 ABI (`ziskasm/zisklib/zkvm/u256_le.zisk`,
/// ids from `zisk-definitions`' `zkvmcall.rs`). The transpiler expands each `csrs` sequence into
/// the routine's body on the registers it names: no call, no argument moves and no registers to
/// save, since a body writes only memory and ZisK's scratch registers r32..r39, and its parameter
/// blocks are static, preset but for the pointers. Each body reads every operand before it writes
/// the result, so the result may be any operand's word. A result off an 8-byte boundary takes a
/// slower path; every `Word` is aligned.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
pub(crate) mod zkvmcall {
    use super::Word;

    /// The routine `$id` on `$a`, `$b` and `$out`: argument 0 rides on the zkvmcall itself and
    /// each later one on the next argument CSR, 0x8e0 on, in order and with no instruction between.
    macro_rules! three {
        ($id:literal, $a:expr, $b:expr, $out:expr) => {
            // SAFETY: the caller's; the body touches only the operands, its own static blocks and
            // ZisK's scratch registers.
            unsafe {
                core::arch::asm!(
                    concat!("csrs ", $id, ", {a}"),
                    "csrs 0x8e0, {b}",
                    "csrs 0x8e1, {out}",
                    a = in(reg) $a,
                    b = in(reg) $b,
                    out = in(reg) $out,
                    options(nostack, preserves_flags),
                )
            }
        };
    }

    macro_rules! four {
        ($id:literal, $a:expr, $b:expr, $n:expr, $out:expr) => {
            // SAFETY: as for `three!`.
            unsafe {
                core::arch::asm!(
                    concat!("csrs ", $id, ", {a}"),
                    "csrs 0x8e0, {b}",
                    "csrs 0x8e1, {n}",
                    "csrs 0x8e2, {out}",
                    a = in(reg) $a,
                    b = in(reg) $b,
                    n = in(reg) $n,
                    out = in(reg) $out,
                    options(nostack, preserves_flags),
                )
            }
        };
    }

    /// `zkvm_u256_le_add`: `*out = a + b mod 2^256`.
    #[inline(always)]
    pub unsafe fn add(a: *const Word, b: *const Word, out: *mut Word) {
        three!("0x886", a, b, out)
    }

    /// `zkvm_u256_le_sub`: `*out = a - b mod 2^256`.
    #[inline(always)]
    pub unsafe fn sub(a: *const Word, b: *const Word, out: *mut Word) {
        three!("0x887", a, b, out)
    }

    /// `zkvm_u256_le_mul`: `*out = a * b mod 2^256`.
    #[inline(always)]
    pub unsafe fn mul(a: *const Word, b: *const Word, out: *mut Word) {
        three!("0x888", a, b, out)
    }

    /// `zkvm_u256_le_addmod`: `*out = (a + b) mod n`, 0 for a zero `n`.
    #[inline(always)]
    pub unsafe fn add_mod(a: *const Word, b: *const Word, n: *const Word, out: *mut Word) {
        four!("0x889", a, b, n, out)
    }

    /// `zkvm_u256_le_mulmod`: `*out = (a * b) mod n`, 0 for a zero `n`.
    #[inline(always)]
    pub unsafe fn mul_mod(a: *const Word, b: *const Word, n: *const Word, out: *mut Word) {
        four!("0x88a", a, b, n, out)
    }

    /// `zkvm_u256_le_signextend`: `*out` = `value` sign-extended from byte `b`, `value` for a
    /// `b` of 31 or more.
    #[inline(always)]
    pub unsafe fn sign_extend(b: *const Word, value: *const Word, out: *mut Word) {
        three!("0x89a", b, value, out)
    }

    /// `zkvm_u256_le_sgt`: `*out` = 1 when `a > b` as two's complement words, else 0.
    #[inline(always)]
    pub unsafe fn signed_greater(a: *const Word, b: *const Word, out: *mut Word) {
        three!("0x88f", a, b, out)
    }

    /// `zkvm_u256_le_byte`: `*out` = byte `i` of `value` counted from the most significant, 0
    /// for an `i` of 32 or more.
    #[inline(always)]
    pub unsafe fn byte(i: *const Word, value: *const Word, out: *mut Word) {
        three!("0x896", i, value, out)
    }

    /// `zkvm_u256_le_shl`: `*out = value << shift`, 0 for a shift of 256 or more.
    #[inline(always)]
    pub unsafe fn shl(shift: *const Word, value: *const Word, out: *mut Word) {
        three!("0x897", shift, value, out)
    }

    /// `zkvm_u256_le_shr`: `*out = value >> shift`, 0 for a shift of 256 or more.
    #[inline(always)]
    pub unsafe fn shr(shift: *const Word, value: *const Word, out: *mut Word) {
        three!("0x898", shift, value, out)
    }

    /// `zkvm_u256_le_sar`: `*out = value >> shift` with copies of the sign bit shifted in, so 0
    /// or all ones for a shift of 256 or more.
    #[inline(always)]
    pub unsafe fn sar(shift: *const Word, value: *const Word, out: *mut Word) {
        three!("0x899", shift, value, out)
    }
}

/// What the zkvmcalls compute, so the ZisK arm runs on the host in tests: every operand read
/// before the result is written, as the bodies do.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
pub(crate) mod zkvmcall {
    use super::Word;
    use primitives::U256;

    pub unsafe fn add(a: *const Word, b: *const Word, out: *mut Word) {
        let (a, b) = unsafe { (U256(*a), U256(*b)) };
        unsafe { *out = a.wrapping_add(b).0 };
    }

    pub unsafe fn sub(a: *const Word, b: *const Word, out: *mut Word) {
        let (a, b) = unsafe { (U256(*a), U256(*b)) };
        unsafe { *out = a.wrapping_sub(b).0 };
    }

    pub unsafe fn mul(a: *const Word, b: *const Word, out: *mut Word) {
        let (a, b) = unsafe { (U256(*a), U256(*b)) };
        unsafe { *out = a.wrapping_mul(b).0 };
    }

    pub unsafe fn add_mod(a: *const Word, b: *const Word, n: *const Word, out: *mut Word) {
        let (a, b, n) = unsafe { (U256(*a), U256(*b), U256(*n)) };
        unsafe { *out = a.add_mod(b, n).0 };
    }

    pub unsafe fn mul_mod(a: *const Word, b: *const Word, n: *const Word, out: *mut Word) {
        let (a, b, n) = unsafe { (U256(*a), U256(*b), U256(*n)) };
        unsafe { *out = a.mul_mod(b, n).0 };
    }

    pub unsafe fn sign_extend(b: *const Word, value: *const Word, out: *mut Word) {
        let (b, value) = unsafe { (U256(*b), U256(*value)) };
        unsafe { *out = value.sign_extend(b).0 };
    }

    pub unsafe fn signed_greater(a: *const Word, b: *const Word, out: *mut Word) {
        let (a, b) = unsafe { (U256(*a), U256(*b)) };
        unsafe { *out = [u64::from(a.signed_cmp(&b).is_gt()), 0, 0, 0] };
    }

    pub unsafe fn byte(i: *const Word, value: *const Word, out: *mut Word) {
        let (i, value) = unsafe { (U256(*i), U256(*value)) };
        unsafe { *out = value.byte_at(i).0 };
    }

    pub unsafe fn shl(shift: *const Word, value: *const Word, out: *mut Word) {
        let (shift, value) = unsafe { (U256(*shift), U256(*value)) };
        unsafe { *out = value.shift_left(shift).0 };
    }

    pub unsafe fn shr(shift: *const Word, value: *const Word, out: *mut Word) {
        let (shift, value) = unsafe { (U256(*shift), U256(*value)) };
        unsafe { *out = value.shift_right(shift).0 };
    }

    pub unsafe fn sar(shift: *const Word, value: *const Word, out: *mut Word) {
        let (shift, value) = unsafe { (U256(*shift), U256(*value)) };
        unsafe { *out = value.arithmetic_shift_right(shift).0 };
    }
}

#[cfg(any(test, all(target_os = "zkvm", target_vendor = "zisk")))]
mod zisk_arm {
    use core::mem::MaybeUninit;

    use super::{
        ONE, U256, Word, ZERO, div_rem_native, is_negative, is_one, is_zero, params, syscall,
        zkvmcall,
    };
    use crate::interpreter::put;

    /// EXP with an odd base takes the exponent's low `LOW_BITS` bits by square-and-multiply
    /// and the rest from a binomial series up to its `D^TERMS` term (see [`exp`]).
    pub(super) const LOW_BITS: u32 = 27;
    pub(super) const TERMS: u32 = 8;
    // Every series term past `TERMS` is a multiple of 2^((TERMS + 1) * (LOW_BITS + 2)), and
    // the low bits come from the exponent's first limb.
    const _: () = assert!((TERMS + 1) * (LOW_BITS + 2) >= 256 && LOW_BITS < 64);

    /// Each `i` in `2..=TERMS` as `2^shift * odd`, with `odd`'s inverse mod 2^256 when `odd`
    /// is not 1.
    pub(super) const DIVISORS: [(u32, Option<Word>); TERMS as usize - 1] = [
        (1, None),
        (0, Some(INVERSE_3)),
        (2, None),
        (0, Some(INVERSE_5)),
        (1, Some(INVERSE_3)),
        (0, Some(INVERSE_7)),
        (3, None),
    ];
    const INVERSE_3: Word = [
        0xaaaa_aaaa_aaaa_aaab,
        0xaaaa_aaaa_aaaa_aaaa,
        0xaaaa_aaaa_aaaa_aaaa,
        0xaaaa_aaaa_aaaa_aaaa,
    ];
    const INVERSE_5: Word = [
        0xcccc_cccc_cccc_cccd,
        0xcccc_cccc_cccc_cccc,
        0xcccc_cccc_cccc_cccc,
        0xcccc_cccc_cccc_cccc,
    ];
    const INVERSE_7: Word = [
        0x6db6_db6d_b6db_6db7,
        0xb6db_6db6_db6d_b6db,
        0xdb6d_b6db_6db6_db6d,
        0x6db6_db6d_b6db_6db6,
    ];

    /// `*out = a * b mod 2^256`; `out` may be `a` or `b`.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one word.
    #[inline(always)]
    pub unsafe fn mul_into(a: *const Word, b: *const Word, out: *mut Word) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::mul(a, b, out) };
    }

    #[cfg(test)]
    pub fn mul(a: &Word, b: &Word) -> Word {
        let mut result = ZERO;
        // SAFETY: three live words.
        unsafe { mul_into(a, b, &mut result) };
        result
    }

    /// `a * b mod 2^256` on one `arith256`, unscoped, for EXP's odd bases, whose scope is open
    /// already: a scope entered inside its own tag marks nothing but still pays its bookkeeping.
    pub(super) fn low_product(a: &Word, b: &Word) -> Word {
        // Left uninitialized: zeroing them costs two DMA memsets a call on ZisK.
        let mut low = MaybeUninit::<Word>::uninit();
        let mut high = MaybeUninit::<Word>::uninit();
        let mut block = params::Arith256 {
            a,
            b,
            c: &ZERO,
            dl: low.as_mut_ptr(),
            dh: high.as_mut_ptr(),
        };
        // SAFETY: every pointer in the block is a live, 8-aligned word.
        unsafe { syscall::syscall_arith256(&mut block) };
        // SAFETY: arith256 wrote both halves.
        unsafe { low.assume_init() }
    }

    /// `a * b`, without the syscall when `b` is one.
    fn times(a: &Word, b: &Word) -> Word {
        if is_one(b) { *a } else { low_product(a, b) }
    }

    /// `word >> shift` for a `shift` below 64.
    pub(super) fn shift_right_small(word: &Word, shift: u32) -> Word {
        let [a, b, c, d] = *word;
        // `x << 1 << (63 - shift)` is `x << (64 - shift)`, and 0 for a zero shift, where a
        // single `x << 64` would overflow.
        let carry = |x: u64| x << 1 << (63 - shift);
        [
            a >> shift | carry(b),
            b >> shift | carry(c),
            c >> shift | carry(d),
            d >> shift,
        ]
    }

    /// `*out = (a + b) mod modulus`, 0 for a zero modulus; `out` may be any operand.
    ///
    /// # Safety
    ///
    /// `a`, `b` and `modulus` are readable and `out` writable for one word.
    #[inline(always)]
    pub unsafe fn add_mod_into(
        a: *const Word,
        b: *const Word,
        modulus: *const Word,
        out: *mut Word,
    ) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::add_mod(a, b, modulus, out) };
    }

    /// `*out = (a * b) mod modulus` on the full product, 0 for a zero modulus.
    ///
    /// # Safety
    ///
    /// As [`add_mod_into`].
    #[inline(always)]
    pub unsafe fn mul_mod_into(
        a: *const Word,
        b: *const Word,
        modulus: *const Word,
        out: *mut Word,
    ) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::mul_mod(a, b, modulus, out) };
    }

    /// `*out` = SIGNEXTEND of `value` from byte `byte_index`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// `byte_index` and `value` are readable and `out` writable for one word.
    #[inline(always)]
    pub unsafe fn sign_extend_into(byte_index: *const Word, value: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::sign_extend(byte_index, value, out) };
    }

    /// `*out` = 1 when `a > b` as two's complement words, else 0; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one word.
    #[inline(always)]
    pub unsafe fn signed_greater_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        unsafe { zkvmcall::signed_greater(a, b, out) };
    }

    #[cfg(test)]
    pub fn add_mod(a: &Word, b: &Word, modulus: &Word) -> Word {
        let mut result = ZERO;
        // SAFETY: four live words.
        unsafe { add_mod_into(a, b, modulus, &mut result) };
        result
    }

    #[cfg(test)]
    pub fn mul_mod(a: &Word, b: &Word, modulus: &Word) -> Word {
        let mut result = ZERO;
        // SAFETY: four live words.
        unsafe { mul_mod_into(a, b, modulus, &mut result) };
        result
    }

    /// `*out = a mod b`, 0 for a zero `b`, on one `arith256_mod` that proves itself, where the
    /// hinted division also fetches the quotient and checks it with `arith256`; `out` may be
    /// either operand.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one word.
    #[inline(always)]
    pub unsafe fn rem_into(a: *const Word, b: *const Word, out: *mut Word) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        unsafe { remainder_into(a, b, out) };
    }

    /// [`rem_into`] without its profile scope, for SMOD's, which already holds it.
    ///
    /// A divisor wider than one limb is tested first and goes straight to `arith256_mod`: it is
    /// not zero and has no native path, and it is the common case. A one-limb
    /// divisor then takes the zero check and, with a one-limb dividend, the native remainder.
    #[inline(always)]
    unsafe fn remainder_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        let (dividend, divisor) = unsafe { (&*a, &*b) };
        if divisor[1] | divisor[2] | divisor[3] != 0 {
            // SAFETY: guaranteed by the caller, and the divisor is not zero.
            unsafe { syscall::reduce(a, b, out) };
            return;
        }
        let low = divisor[0];
        if low == 0 {
            // SAFETY: guaranteed by the caller; both operands were read.
            unsafe { put(out, ZERO) };
            return;
        }
        if dividend[1] | dividend[2] | dividend[3] == 0 {
            // SAFETY: guaranteed by the caller; both operands were read.
            unsafe { put(out, [dividend[0] % low, 0, 0, 0]) };
            return;
        }
        // SAFETY: guaranteed by the caller, and the divisor is not zero.
        unsafe { syscall::reduce(a, b, out) };
    }

    #[cfg(test)]
    pub fn rem(a: &Word, b: &Word) -> Word {
        let mut result = ZERO;
        // SAFETY: three live words.
        unsafe { rem_into(a, b, &mut result) };
        result
    }

    /// SMOD in place: `*divisor_out` = the remainder of the magnitudes with the dividend's
    /// sign, 0 for a zero divisor (`vm/instructions/arithmetic.py:smod`). The dividend's word
    /// may be overwritten. As in SDIV, each operand becomes its magnitude where it lies, and the
    /// remainder its negation for a negative dividend, on the `sub` zkvmcall, whose body keeps
    /// its work out of the registers the threaded handler holds: negated in copies, the
    /// operands made the handler save six registers on every path.
    ///
    /// # Safety
    ///
    /// `dividend` and `divisor_out` are readable and writable for one 8-aligned word.
    #[inline(always)]
    pub unsafe fn signed_rem_in_place(dividend: *mut Word, divisor_out: *mut Word) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        let (dividend_negative, divisor_negative) =
            unsafe { (is_negative(&*dividend), is_negative(&*divisor_out)) };
        if dividend_negative {
            // SAFETY: guaranteed by the caller; the body reads its operands before it writes.
            unsafe { zkvmcall::sub(&ZERO, dividend, dividend) };
        }
        if divisor_negative {
            // SAFETY: as above.
            unsafe { zkvmcall::sub(&ZERO, divisor_out, divisor_out) };
        }
        // SAFETY: guaranteed by the caller; `remainder_into` reads both before it writes.
        unsafe { remainder_into(dividend, divisor_out, divisor_out) };
        if dividend_negative {
            // SAFETY: as above.
            unsafe { zkvmcall::sub(&ZERO, divisor_out, divisor_out) };
        }
    }

    /// The division hint's check: `q * b + r`, which `arith256` computed over 512 bits into
    /// `low` and `high`, equals `a` with a zero high half, and
    /// `r < b`. Euclid's division has exactly one such pair, so an answer that passes is the
    /// true one, and any other halts here before it is used. An honest answer always passes.
    /// In line, since a call would make DIV's threaded handler save its registers around it.
    #[inline(always)]
    pub(super) fn check_division(a: &Word, b: &Word, remainder: &Word, low: &Word, high: &Word) {
        assert!(low == a, "Quotient does not satisfy the division lemma");
        assert!(
            is_zero(high),
            "Quotient does not satisfy the division lemma (high part is not zero)"
        );
        assert!(
            U256(*remainder) < U256(*b),
            "Remainder must be less than the divisor"
        );
    }

    /// `*out = a / b`, 0 for a zero `b`; `out` may be either operand.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one 8-aligned word.
    #[inline(always)]
    pub unsafe fn div_into(a: *const Word, b: *const Word, out: *mut Word) {
        crypto::profile_scope!(U256);
        // SAFETY: guaranteed by the caller.
        unsafe { quotient_into(a, b, out) };
    }

    /// [`div_into`] without its profile scope, for SDIV's, which already holds it.
    #[inline(always)]
    unsafe fn quotient_into(a: *const Word, b: *const Word, out: *mut Word) {
        // SAFETY: guaranteed by the caller.
        let (dividend, divisor) = unsafe { (&*a, &*b) };
        if let Some((quotient, _)) = div_rem_native(dividend, divisor) {
            // SAFETY: guaranteed by the caller; both operands were read.
            unsafe { put(out, quotient) };
            return;
        }
        // SAFETY: guaranteed by the caller, and `div_rem_native` answered every zero divisor.
        let [quotient, ..] = unsafe { &*hinted_division(a, b) };
        // A plain copy, which ZisK runs as one DMA copy: memory to memory, it costs less than
        // `put`'s four loads and four stores.
        // SAFETY: guaranteed by the caller; the check read both operands.
        unsafe { *out = *quotient };
    }

    /// The quotient, the remainder and `q * b + r` of the division hint for `a / b`, after
    /// [`check_division`].
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable, 8-aligned words, and `b` is not zero.
    #[inline(always)]
    unsafe fn hinted_division(a: *const Word, b: *const Word) -> *const [Word; 4] {
        // SAFETY: guaranteed by the caller.
        let words = unsafe { syscall::division_hint(a, b) };
        // SAFETY: the hint's words are live until the next division, and `a` and `b` as above.
        let ([_, remainder, low, high], dividend, divisor) = unsafe { (&*words, &*a, &*b) };
        check_division(dividend, divisor, remainder, low, high);
        words
    }

    /// SDIV in place: `*divisor_out` = the quotient of the magnitudes, negated when the signs
    /// differ; 0 for a zero divisor, and -2^255 / -1 wraps to -2^255 on its own (its magnitudes
    /// divide to 2^255 and the signs agree) (`vm/instructions/arithmetic.py:sdiv`). The dividend's
    /// word is left holding its magnitude.
    ///
    /// # Safety
    ///
    /// `dividend` and `divisor_out` are readable and writable, 8-aligned words.
    #[inline(always)]
    pub unsafe fn signed_div_in_place(dividend: *mut Word, divisor_out: *mut Word) {
        crypto::profile_scope!(U256);
        // Each operand becomes its magnitude where it lies, on the `sub` zkvmcall, whose body
        // keeps its work out of the registers the threaded handler holds.
        // SAFETY: guaranteed by the caller.
        let (dividend_negative, divisor_negative) =
            unsafe { (is_negative(&*dividend), is_negative(&*divisor_out)) };
        if dividend_negative {
            // SAFETY: guaranteed by the caller; the body reads its operands before it writes.
            unsafe { zkvmcall::sub(&ZERO, dividend, dividend) };
        }
        if divisor_negative {
            // SAFETY: as above.
            unsafe { zkvmcall::sub(&ZERO, divisor_out, divisor_out) };
        }
        // SAFETY: guaranteed by the caller; `quotient_into` reads both before it writes.
        unsafe { quotient_into(dividend, divisor_out, divisor_out) };
        if dividend_negative != divisor_negative {
            // SAFETY: as above.
            unsafe { zkvmcall::sub(&ZERO, divisor_out, divisor_out) };
        }
    }

    /// Quotient and remainder, both zero for a zero divisor.
    #[cfg(test)]
    pub fn div_rem(a: &Word, b: &Word) -> (Word, Word) {
        if let Some(result) = div_rem_native(a, b) {
            return result;
        }
        // SAFETY: two live, 8-aligned words, and a nonzero divisor.
        let [quotient, remainder, ..] = unsafe { *hinted_division(a, b) };
        (quotient, remainder)
    }

    /// `base ^ exponent mod 2^256` (`vm/instructions/arithmetic.py:exp`). Zero, a power of
    /// two and -1 have closed forms, and an even base's power is a multiple of 2^exponent,
    /// so 0 from 256 on; an odd base with an exponent past `LOW_BITS` bits takes
    /// [`odd_power`]'s series, and anything else square-and-multiply from the top set bit,
    /// each step one `arith256`.
    pub fn exp(base: &Word, exponent: &Word) -> Word {
        crypto::profile_scope!(U256);
        let bits = U256(*exponent).bits();
        if bits == 0 {
            return ONE;
        }
        let [b0, b1, b2, b3] = *base;
        let short_exponent = bits <= 8;
        match b0.count_ones() + b1.count_ones() + b2.count_ones() + b3.count_ones() {
            0 => return ZERO,
            1 => {
                let shift = U256(*base).bits() - 1;
                return match (shift, short_exponent) {
                    (0, _) => ONE,
                    (_, false) => ZERO,
                    (_, true) => {
                        // Below 2^16. Built limb by limb: a general shift zeroes a word first,
                        // a DMA memset on ZisK.
                        let bit = u64::from(shift) * exponent[0];
                        let limb = 1 << (bit % 64);
                        match bit / 64 {
                            0 => [limb, 0, 0, 0],
                            1 => [0, limb, 0, 0],
                            2 => [0, 0, limb, 0],
                            3 => [0, 0, 0, limb],
                            _ => ZERO,
                        }
                    }
                };
            }
            256 => return if exponent[0] & 1 == 1 { *base } else { ONE },
            _ if b0 & 1 == 0 && !short_exponent => return ZERO,
            _ => {}
        }
        if b0 & 1 == 1 && bits > LOW_BITS {
            return odd_power(base, exponent);
        }
        let mut result = *base;
        let mut high = MaybeUninit::<Word>::uninit();
        // arith256 reads a, b and c before it writes dl and dh (`opc_arith256` loads them all
        // first; the circuit puts reads at memory step 2 and writes at 3), so each product
        // overwrites its own factor and nothing is copied. Raw pointers only: a shared and a
        // mutable reference to `result` at once would be undefined behavior in Rust.
        let at: *mut Word = &mut result;
        let high_at = high.as_mut_ptr();
        let mut square = params::Arith256 {
            a: at,
            b: at,
            c: &ZERO,
            dl: at,
            dh: high_at,
        };
        let mut times_base = params::Arith256 {
            a: at,
            b: base,
            c: &ZERO,
            dl: at,
            dh: high_at,
        };
        let mut index = bits - 1;
        while index > 0 {
            index -= 1;
            // SAFETY: every pointer in the block is a live, 8-aligned word.
            unsafe { syscall::syscall_arith256(&mut square) };
            let limb = exponent.get((index / 64) as usize).copied().unwrap_or(0);
            if (limb >> (index % 64)) & 1 == 1 {
                // SAFETY: as above; `base` is the caller's word, not `result`.
                unsafe { syscall::syscall_arith256(&mut times_base) };
            }
        }
        result
    }

    /// [`exp`] of an odd base and an exponent past `LOW_BITS` bits, out of line and cold so
    /// that the other cases do not save the registers its work needs.
    ///
    /// Square-and-multiply pays a squaring per exponent bit. An odd base skips all but
    /// `LOW_BITS` of them: `base^(2^LOW_BITS) = 1 + d` with `d` a multiple of
    /// `2^(LOW_BITS + 2)`, by lifting the exponent
    /// (`v2(b^(2^k) - 1) = v2(b - 1) + v2(b + 1) + k - 1` for odd `b`). So with
    /// `m = exponent >> LOW_BITS`, `base^exponent = base^(exponent mod 2^LOW_BITS) * (1 + d)^m`,
    /// and the binomial terms `C(m, j) * d^j` of `(1 + d)^m` vanish mod 2^256 from
    /// `j = TERMS + 1` on.
    #[cold]
    #[inline(never)]
    fn odd_power(base: &Word, exponent: &Word) -> Word {
        crypto::profile_scope!(U256);
        let (low, power) = split_powers(base, exponent[0]);
        let high = U256(shift_right_small(exponent, LOW_BITS));
        let d = U256(power).wrapping_sub(U256::ONE);
        times(&binomial(high, d), &low)
    }

    /// `(base^(exponent mod 2^LOW_BITS), base^(2^LOW_BITS))`, squaring from the low bit, each
    /// product in place as in [`exp`].
    fn split_powers(base: &Word, exponent: u64) -> (Word, Word) {
        let (mut power, mut low) = (*base, ONE);
        let mut high = MaybeUninit::<Word>::uninit();
        let (power_at, low_at): (*mut Word, *mut Word) = (&mut power, &mut low);
        let high_at = high.as_mut_ptr();
        let mut square = params::Arith256 {
            a: power_at,
            b: power_at,
            c: &ZERO,
            dl: power_at,
            dh: high_at,
        };
        let mut times_power = params::Arith256 {
            a: low_at,
            b: power_at,
            c: &ZERO,
            dl: low_at,
            dh: high_at,
        };
        let mut started = false;
        for index in 0..LOW_BITS {
            if (exponent >> index) & 1 == 1 {
                if started {
                    // SAFETY: every pointer in the block is a live, 8-aligned word.
                    unsafe { syscall::syscall_arith256(&mut times_power) };
                } else {
                    // SAFETY: two live words.
                    unsafe { low_at.write(power_at.read()) };
                    started = true;
                }
            }
            // SAFETY: every pointer in the block is a live, 8-aligned word.
            unsafe { syscall::syscall_arith256(&mut square) };
        }
        (low, power)
    }

    /// `(1 + d)^m mod 2^256` for `d` a multiple of `2^(LOW_BITS + 2)`, as
    /// `sum_{j <= TERMS} C(m, j) * d^j` in Horner form:
    /// `1 + x_1 * (1 + x_2 * (... (1 + x_TERMS)))` with `x_i = (m - i + 1) * d / i`.
    fn binomial(m: U256, d: U256) -> Word {
        let mut numerator = U256(low_product(
            &m.wrapping_sub(U256::from_u64((TERMS - 1).into())).0,
            &d.0,
        ));
        let mut sum = ONE;
        for (shift, inverse) in DIVISORS.iter().rev() {
            // The shift drops the true quotient's top `shift` bits, which changes `x_i` by a
            // multiple of 2^(256 - shift). Every `x_i` is then multiplied by `x_1 = m * d`, a
            // multiple of 2^(LOW_BITS + 2), so that error vanishes mod 2^256. It holds only while
            // every shifted term stays a factor of `x_1`.
            let quotient = shift_right_small(&numerator.0, *shift);
            let term = match inverse {
                Some(inverse) => low_product(&quotient, inverse),
                None => quotient,
            };
            sum = U256(times(&term, &sum)).wrapping_add(U256::ONE).0;
            numerator = numerator.wrapping_add(d);
        }
        U256(times(&numerator.0, &sum)).wrapping_add(U256::ONE).0
    }

    /// `*b_out = *a + *b_out`, or `*a - *b_out` when `sub`, written over `b_out`.
    ///
    /// # Safety
    ///
    /// `a` is readable and `b_out` readable and writable for one 8-aligned word.
    #[cfg(any(test, feature = "add256-inplace"))]
    #[inline(always)]
    pub unsafe fn add_sub_in_place(a: *const Word, b_out: *mut Word, sub: bool) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            if sub {
                zkvmcall::sub(a, b_out, b_out);
            } else {
                zkvmcall::add(a, b_out, b_out);
            }
        }
    }

    /// `*out = *a + *b`, or `*a - *b` when `sub`; `out` may be either operand, since the
    /// routines read both before they write.
    ///
    /// # Safety
    ///
    /// `a` and `b` are readable and `out` writable for one 8-aligned word.
    #[cfg(any(test, feature = "add256-inplace"))]
    #[inline(always)]
    pub unsafe fn add_sub_into(a: *const Word, b: *const Word, out: *mut Word, sub: bool) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            if sub {
                zkvmcall::sub(a, b, out);
            } else {
                zkvmcall::add(a, b, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Any width from 0 to 256 bits, so short values and zero high limbs come up as often as
    /// full ones.
    fn operand(state: &mut u64) -> Word {
        let value = U256([next(state), next(state), next(state), next(state)]);
        match next(state) % 6 {
            0 => ZERO,
            1 => ONE,
            2 => U256::MAX.0,
            _ => value.shift_right(U256::from_u64(next(state) % 256)).0,
        }
    }

    #[test]
    fn both_arms_agree_on_random_operands() {
        let mut state = 0x7a15_u64;
        for _ in 0..20_000 {
            let (a, b, m) = (
                operand(&mut state),
                operand(&mut state),
                operand(&mut state),
            );
            assert_eq!(
                zisk_arm::mul(&a, &b),
                host_arm::mul(&a, &b),
                "mul {a:x?} {b:x?}"
            );
            assert_eq!(
                zisk_arm::add_mod(&a, &b, &m),
                host_arm::add_mod(&a, &b, &m),
                "addmod {a:x?} {b:x?} {m:x?}"
            );
            assert_eq!(
                zisk_arm::mul_mod(&a, &b, &m),
                host_arm::mul_mod(&a, &b, &m),
                "mulmod {a:x?} {b:x?} {m:x?}"
            );
            assert_eq!(
                zisk_arm::div_rem(&a, &b),
                host_arm::div_rem(&a, &b),
                "divmod {a:x?} {b:x?}"
            );
            assert_eq!(
                zisk_arm::rem(&a, &b),
                host_arm::div_rem(&a, &b).1,
                "mod {a:x?} {b:x?}"
            );
            let small_exponent = [next(&mut state) % 70_000, 0, 0, 0];
            for exponent in [b, small_exponent] {
                assert_eq!(
                    zisk_arm::exp(&a, &exponent),
                    host_arm::exp(&a, &exponent),
                    "exp {a:x?} {exponent:x?}"
                );
            }
        }
    }

    /// The in-place forms the MUL, ADDMOD and MULMOD arms call give the value forms' results
    /// whichever operand's word they write over, in both arms: the arms pass the second
    /// operand's or the modulus's slot as the result.
    #[test]
    fn in_place_forms_write_over_any_operand() {
        type Ternary = unsafe fn(*const Word, *const Word, *const Word, *mut Word);
        type Value = fn(&Word, &Word, &Word) -> Word;
        type Binary = unsafe fn(*const Word, *const Word, *mut Word);
        let ternary: [(Ternary, Value); 4] = [
            (zisk_arm::add_mod_into, host_arm::add_mod),
            (host_arm::add_mod_into, host_arm::add_mod),
            (zisk_arm::mul_mod_into, host_arm::mul_mod),
            (host_arm::mul_mod_into, host_arm::mul_mod),
        ];
        let binary: [Binary; 2] = [zisk_arm::mul_into, host_arm::mul_into];
        let mut state = 0x1e_u64;
        for _ in 0..5_000 {
            let operands = [
                operand(&mut state),
                operand(&mut state),
                operand(&mut state),
            ];
            let [a, b, n] = operands;
            for over in 0..3 {
                for (into, value) in ternary {
                    let mut words = operands;
                    let at = words.as_mut_ptr();
                    // SAFETY: three live words; every form reads its operands before it writes.
                    let result = unsafe {
                        into(at, at.add(1), at.add(2), at.add(over));
                        *at.add(over)
                    };
                    assert_eq!(
                        result,
                        value(&a, &b, &n),
                        "{a:x?} {b:x?} {n:x?} over {over}"
                    );
                }
                if over < 2 {
                    for into in binary {
                        let mut words = operands;
                        let at = words.as_mut_ptr();
                        // SAFETY: as above.
                        let result = unsafe {
                            into(at, at.add(1), at.add(over));
                            *at.add(over)
                        };
                        assert_eq!(result, host_arm::mul(&a, &b), "{a:x?} {b:x?} over {over}");
                    }
                }
            }
        }
    }

    /// `vm/instructions/arithmetic.py:signextend` on big-endian bytes, as the spec writes it.
    fn spec_sign_extend(byte_num: &Word, value: &Word) -> Word {
        if U256(*byte_num) > U256::from_u64(31) {
            return *value;
        }
        let kept = 31 - byte_num[0] as usize;
        let bytes = U256(*value).to_be_bytes();
        let mut result = [if bytes[kept] >> 7 == 1 { 0xff } else { 0 }; 32];
        result[kept..].copy_from_slice(&bytes[kept..]);
        U256::from_be_bytes(&result).0
    }

    /// SIGNEXTEND in both arms gives the spec's result written to a third word, over the value
    /// (the interpreter's slot) or over the byte index, for every byte index up to 33, with the
    /// sign bit both clear and set, and for indices whose high limbs are not zero.
    #[test]
    fn sign_extend_follows_the_spec_over_either_operand() {
        type Into = unsafe fn(*const Word, *const Word, *mut Word);
        let forms: [Into; 2] = [zisk_arm::sign_extend_into, host_arm::sign_extend_into];
        let mut indices: Vec<Word> = (0..=33).map(|index| [index, 0, 0, 0]).collect();
        indices.extend([
            [0, 1, 0, 0],
            [3, 1, 0, 0],
            [7, 0, 1, 0],
            [30, 0, 0, 1],
            U256::MAX.0,
        ]);
        let mut state = 0x5e_u64;
        for _ in 0..200 {
            let random = operand(&mut state);
            let bit = next(&mut state) % 256;
            let sign_set = U256(random) | U256::ONE.shift_left(U256::from_u64(bit));
            let sign_clear = U256(random) & !U256::ONE.shift_left(U256::from_u64(bit));
            for value in [random, sign_set.0, sign_clear.0, ZERO, U256::MAX.0] {
                for byte_num in &indices {
                    let expected = spec_sign_extend(byte_num, &value);
                    for into in forms {
                        let mut separate = ZERO;
                        let (mut over_value, mut over_index) = (value, *byte_num);
                        let (value_slot, index_slot) = (&raw mut over_value, &raw mut over_index);
                        // SAFETY: live words; each form reads both operands before it writes.
                        unsafe {
                            into(byte_num, &value, &mut separate);
                            into(byte_num, value_slot, value_slot);
                            into(index_slot, &value, index_slot);
                        }
                        assert_eq!(
                            [separate, over_value, over_index],
                            [expected; 3],
                            "{byte_num:x?} {value:x?}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            spec_sign_extend(&[3, 0, 0, 0], &[0xffda_dada, 0, 0, 0]),
            [0xffff_ffff_ffda_dada, u64::MAX, u64::MAX, u64::MAX]
        );
    }

    /// SGT in both arms gives `vm/instructions/comparison.py:signed_greater_than`'s result, the
    /// unsigned order of the words with their sign bits flipped, written to a third word or over
    /// either operand.
    #[test]
    fn signed_greater_follows_the_spec_over_either_operand() {
        type Into = unsafe fn(*const Word, *const Word, *mut Word);
        let forms: [Into; 2] = [zisk_arm::signed_greater_into, host_arm::signed_greater_into];
        let min = [0, 0, 0, 1 << 63];
        let edges = [
            ZERO,
            ONE,
            U256::MAX.0,
            min,
            [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1],
        ];
        let mut state = 0x56_u64;
        let mut pairs: Vec<(Word, Word)> = Vec::new();
        for a in edges {
            for b in edges {
                pairs.push((a, b));
            }
        }
        for _ in 0..20_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            let mut top_equal = b;
            top_equal[3] = a[3];
            pairs.extend([
                (a, b),
                (a, a),
                (a, top_equal),
                (U256(a).wrapping_neg().0, b),
            ]);
        }
        for (a, b) in pairs {
            let flip = |word: Word| U256(word) ^ U256(min);
            let expected = [u64::from(flip(a) > flip(b)), 0, 0, 0];
            for into in forms {
                let mut separate = ZERO;
                let (mut over_a, mut over_b) = (a, b);
                let (a_slot, b_slot) = (&raw mut over_a, &raw mut over_b);
                // SAFETY: live words; each form reads both operands before it writes.
                unsafe {
                    into(&a, &b, &mut separate);
                    into(a_slot, &b, a_slot);
                    into(&a, b_slot, b_slot);
                }
                assert_eq!([separate, over_a, over_b], [expected; 3], "{a:x?} {b:x?}");
            }
        }
    }

    /// `vm/instructions/arithmetic.py:smod`: `get_sign(x) * (abs(x) % abs(y))` on the operands
    /// read as two's complement, 0 for a zero `y`.
    fn spec_smod(x: &Word, y: &Word) -> Word {
        let sign = |word: &Word| word[3] >> 63 == 1;
        let abs = |word: &Word| {
            if sign(word) {
                U256(*word).wrapping_neg()
            } else {
                U256(*word)
            }
        };
        if *y == ZERO {
            return ZERO;
        }
        let remainder = abs(x).div_rem(abs(y)).1;
        if sign(x) {
            remainder.wrapping_neg().0
        } else {
            remainder.0
        }
    }

    /// MOD and SMOD in both arms give `vm/instructions/arithmetic.py:mod`'s and `smod`'s results:
    /// MOD's written to a third word, over the dividend or over the divisor (the interpreter's
    /// slot), SMOD's over the divisor, on one-limb operands (the native path), wider ones
    /// (`arith256_mod`), zero, one, the signed extremes and every mix of signs.
    #[test]
    fn mod_and_smod_follow_the_spec_over_either_operand() {
        type Into = unsafe fn(*const Word, *const Word, *mut Word);
        type Spec = fn(&Word, &Word) -> Word;
        let unsigned: Spec = |x, y| {
            if *y == ZERO {
                ZERO
            } else {
                U256(*x).div_rem(U256(*y)).1.0
            }
        };
        let forms: [(Into, Spec); 2] = [
            (zisk_arm::rem_into, unsigned),
            (host_arm::rem_into, unsigned),
        ];
        type InPlace = unsafe fn(*mut Word, *mut Word);
        let in_place: [InPlace; 2] = [zisk_arm::signed_rem_in_place, host_arm::signed_rem_in_place];
        let min = [0, 0, 0, 1 << 63];
        let edges = [
            ZERO,
            ONE,
            [2, 0, 0, 0],
            [7, 0, 0, 0],
            [u64::MAX, 0, 0, 0],
            [0, 1, 0, 0],
            U256::MAX.0,
            U256::from_u64(7).wrapping_neg().0,
            min,
            [1, 0, 0, 1 << 63],
            [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1],
        ];
        let mut pairs: Vec<(Word, Word)> = Vec::new();
        for a in edges {
            for b in edges {
                pairs.push((a, b));
            }
        }
        let mut state = 0x60d_u64;
        for _ in 0..20_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            pairs.extend([
                (a, b),
                (U256(a).wrapping_neg().0, b),
                (a, U256(b).wrapping_neg().0),
                (b, a),
            ]);
        }
        for (a, b) in pairs {
            for (into, spec) in forms {
                let expected = spec(&a, &b);
                let mut separate = ZERO;
                let (mut over_a, mut over_b) = (a, b);
                let (a_slot, b_slot) = (&raw mut over_a, &raw mut over_b);
                // SAFETY: live words; each form reads both operands before it writes.
                unsafe {
                    into(&a, &b, &mut separate);
                    into(a_slot, &b, a_slot);
                    into(&a, b_slot, b_slot);
                }
                assert_eq!([separate, over_a, over_b], [expected; 3], "{a:x?} {b:x?}");
            }
            for signed in in_place {
                let (mut dividend, mut result) = (a, b);
                // SAFETY: two live words.
                unsafe { signed(&mut dividend, &mut result) };
                assert_eq!(result, spec_smod(&a, &b), "{a:x?} {b:x?}");
            }
        }
        assert_eq!(spec_smod(&min, &U256::MAX.0), ZERO);
        assert_eq!(
            spec_smod(&U256::from_u64(7).wrapping_neg().0, &[2, 0, 0, 0]),
            U256::MAX.0
        );
    }

    /// `vm/instructions/arithmetic.py:sdiv`: 0 for a zero divisor, -2^255 for -2^255 / -1, and
    /// otherwise `get_sign(x * y) * (abs(x) // abs(y))` on the operands read as two's complement.
    fn spec_sdiv(x: &Word, y: &Word) -> Word {
        let min = [0, 0, 0, 1 << 63];
        let sign = |word: &Word| word[3] >> 63 == 1;
        let abs = |word: &Word| {
            if sign(word) {
                U256(*word).wrapping_neg()
            } else {
                U256(*word)
            }
        };
        if *y == ZERO {
            return ZERO;
        }
        if *x == min && *y == U256::MAX.0 {
            return min;
        }
        let quotient = abs(x).div_rem(abs(y)).0;
        if sign(x) != sign(y) {
            quotient.wrapping_neg().0
        } else {
            quotient.0
        }
    }

    /// The divisions' edge values: zero, one, one limb, two limbs, the signed extremes and -1.
    fn division_edges() -> [Word; 12] {
        [
            ZERO,
            ONE,
            [2, 0, 0, 0],
            [7, 0, 0, 0],
            [u64::MAX, 0, 0, 0],
            [0, 1, 0, 0],
            [0x33, 0, 1, 0],
            U256::MAX.0,
            U256::from_u64(7).wrapping_neg().0,
            [0, 0, 0, 1 << 63],
            [1, 0, 0, 1 << 63],
            [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 1],
        ]
    }

    /// DIV and SDIV in both arms, the ZisK arm on an honest hint, give
    /// `vm/instructions/arithmetic.py:div`'s and `sdiv`'s results: DIV's written to a third word,
    /// over the dividend or over the divisor (the interpreter's slot), SDIV's over the divisor,
    /// on one-limb operands (the native path), wider ones (the hint), zero, one, the signed
    /// extremes and every mix of signs.
    #[test]
    fn div_and_sdiv_follow_the_spec_over_either_operand() {
        type Into = unsafe fn(*const Word, *const Word, *mut Word);
        type Spec = fn(&Word, &Word) -> Word;
        let unsigned: Spec = |x, y| {
            if *y == ZERO {
                ZERO
            } else {
                U256(*x).div_rem(U256(*y)).0.0
            }
        };
        let forms: [(Into, Spec); 2] = [
            (zisk_arm::div_into, unsigned),
            (host_arm::div_into, unsigned),
        ];
        type InPlace = unsafe fn(*mut Word, *mut Word);
        let in_place: [InPlace; 2] = [zisk_arm::signed_div_in_place, host_arm::signed_div_in_place];
        let mut pairs: Vec<(Word, Word)> = Vec::new();
        for a in division_edges() {
            for b in division_edges() {
                pairs.push((a, b));
            }
        }
        let mut state = 0xd17_u64;
        for _ in 0..20_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            pairs.extend([
                (a, b),
                (U256(a).wrapping_neg().0, b),
                (a, U256(b).wrapping_neg().0),
                (b, a),
            ]);
        }
        for (a, b) in pairs {
            for (into, spec) in forms {
                let expected = spec(&a, &b);
                let mut separate = ZERO;
                let (mut over_a, mut over_b) = (a, b);
                let (a_slot, b_slot) = (&raw mut over_a, &raw mut over_b);
                // SAFETY: live words; each form reads both operands before it writes.
                unsafe {
                    into(&a, &b, &mut separate);
                    into(a_slot, &b, a_slot);
                    into(&a, b_slot, b_slot);
                }
                assert_eq!([separate, over_a, over_b], [expected; 3], "{a:x?} {b:x?}");
            }
            for signed in in_place {
                let (mut dividend, mut result) = (a, b);
                // SAFETY: two live words.
                unsafe { signed(&mut dividend, &mut result) };
                assert_eq!(result, spec_sdiv(&a, &b), "{a:x?} {b:x?}");
            }
        }
        let min = [0, 0, 0, 1 << 63];
        assert_eq!(spec_sdiv(&min, &U256::MAX.0), min);
        assert_eq!(
            spec_sdiv(&U256::from_u64(7).wrapping_neg().0, &[2, 0, 0, 0]),
            U256::from_u64(3).wrapping_neg().0
        );
    }

    /// Every lie of a dishonest executor halts DIV and SDIV in the check, before the result is
    /// written: a separate result word and the divisor's own slot, which the interpreter writes
    /// the quotient over, keep their values.
    #[test]
    fn a_lying_division_hint_halts_before_any_output() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        use syscall::{LIE, Lie};

        // Wide dividends with nonzero remainders, and even divisors, so every lie applies.
        let cases: [(Word, Word); 3] = [
            ([100, 7, 3, 9], [6, 0, 0, 0]),
            (U256::MAX.0, [0, 2, 0, 0]),
            ([5, 0, 0, 1 << 62], [0x22, 0, 1, 0]),
        ];
        let sentinel = [0x5e5e; 4];
        for lie in [
            Lie::Quotient,
            Lie::Remainder,
            Lie::RemainderNotBelow,
            Lie::Wraps,
            Lie::Short,
            Lie::Shifted,
        ] {
            for (a, b) in cases {
                let (mut result, mut over_b, mut dividend, mut signed_b) = (sentinel, b, a, b);
                let b_slot = &raw mut over_b;
                LIE.with(|cell| cell.set(Some(lie)));
                // SAFETY: live words.
                let separate = catch_unwind(AssertUnwindSafe(|| unsafe {
                    zisk_arm::div_into(&a, &b, &mut result)
                }));
                // SAFETY: live words.
                let in_place = catch_unwind(AssertUnwindSafe(|| unsafe {
                    zisk_arm::div_into(&a, b_slot, b_slot)
                }));
                // SAFETY: live words.
                let signed = catch_unwind(AssertUnwindSafe(|| unsafe {
                    zisk_arm::signed_div_in_place(&mut dividend, &mut signed_b)
                }));
                LIE.with(|cell| cell.set(None));
                assert!(
                    separate.is_err() && in_place.is_err() && signed.is_err(),
                    "{lie:?} {a:x?} {b:x?}"
                );
                assert_eq!(
                    (result, over_b, signed_b),
                    (sentinel, b, b),
                    "{lie:?} {a:x?} {b:x?}"
                );
            }
        }
        // The same divisions on an honest answer.
        for (a, b) in cases {
            assert_eq!(zisk_arm::div_rem(&a, &b), host_arm::div_rem(&a, &b));
        }
    }

    /// `vm/instructions/arithmetic.py:exp`'s `pow(base, exponent, 2^256)` at the closed forms
    /// and the wrap.
    #[test]
    fn exp_answers_the_edge_cases() {
        let max = U256::MAX.0;
        let top: Word = [0, 0, 0, 1 << 63];
        let small = |value: u64| [value, 0, 0, 0];
        let cases = [
            (ZERO, ZERO, ONE),
            (ZERO, ONE, ZERO),
            (ZERO, max, ZERO),
            (ONE, ZERO, ONE),
            (ONE, max, ONE),
            (max, ZERO, ONE),
            (max, ONE, max),
            (max, small(2), ONE),
            (max, max, max),
            (max, top, ONE),
            (small(2), small(255), top),
            (small(2), small(256), ZERO),
            (small(2), max, ZERO),
            (small(4), small(127), [0, 0, 0, 1 << 62]),
            (small(4), small(128), ZERO),
            (top, ONE, top),
            (top, small(2), ZERO),
            (small(6), small(256), ZERO),
            (small(3), small(3), small(27)),
            (max, small(3), max),
        ];
        for (base, exponent, expected) in cases {
            assert_eq!(
                zisk_arm::exp(&base, &exponent),
                expected,
                "{base:x?} {exponent:x?}"
            );
            assert_eq!(
                host_arm::exp(&base, &exponent),
                expected,
                "{base:x?} {exponent:x?}"
            );
        }
    }

    /// Every closed form and the square-and-multiply loop against the host arm: every exponent
    /// up to 8 bits, where the even and power-of-two cases end, and random ones of 79, 80, 255
    /// and 256 bits.
    #[test]
    fn exp_matches_the_host_arm_on_every_kind_of_base() {
        let mut state = 0xe1_u64;
        let max = U256::MAX;
        let mut bases = vec![ZERO, ONE, max.0, max.wrapping_sub(U256::ONE).0];
        for shift in [1, 2, 7, 63, 64, 127, 128, 200, 254, 255] {
            let power = U256::ONE.shift_left(U256::from_u64(shift));
            bases.push(power.0);
            bases.push(power.wrapping_add(U256::ONE).0);
            bases.push(power.wrapping_sub(U256::ONE).0);
            bases.push(power.wrapping_mul(U256::from_u64(3)).0);
        }
        for value in [3, 5, 6, 10, 136_279_841, u64::MAX] {
            bases.push([value, 0, 0, 0]);
        }
        for _ in 0..8 {
            let value = operand(&mut state);
            bases.push(value);
            bases.push([value[0] | 1, value[1], value[2], value[3]]);
            bases.push([value[0] & !1, value[1], value[2], value[3]]);
        }
        let mut exponents: Vec<U256> = (0..=257).map(U256::from_u64).collect();
        exponents.extend([max, max.shift_right(U256::ONE), U256([0, 0, 0, 1 << 63])]);
        for width in [79, 80, 255, 256] {
            let top_bit = U256::ONE.shift_left(U256::from_u64(width - 1));
            for _ in 0..4 {
                let value = U256([
                    next(&mut state),
                    next(&mut state),
                    next(&mut state),
                    next(&mut state),
                ]);
                // Below 2^(width - 1), so adding the top bit gives exactly `width` bits.
                exponents
                    .push(top_bit.wrapping_add(value.shift_right(U256::from_u64(257 - width))));
            }
        }
        for base in &bases {
            for exponent in &exponents {
                assert_eq!(
                    zisk_arm::exp(base, &exponent.0),
                    host_arm::exp(base, &exponent.0),
                    "exp {base:x?} {exponent:x?}"
                );
            }
        }
    }

    /// Exponents on both sides of `LOW_BITS` and of every series length up to past `TERMS`,
    /// against bases whose `base^(2^LOW_BITS) - 1` has the fewest factors of two (3 and 5) and
    /// the most.
    #[test]
    fn exp_is_exact_across_the_split() {
        let mut state = 0xe4b_u64;
        let mut bases = vec![
            ZERO,
            ONE,
            U256::MAX.0,
            [0, 0, 0, 1 << 63],
            [1, 0, 0, 1 << 63],
            U256::MAX.shift_right(U256::ONE).0,
        ];
        for value in [2, 3, 5, 6, 7, 11, 13, 136_279_841, u64::MAX] {
            bases.push([value, 0, 0, 0]);
        }
        for shift in [1, 2, 28, 29, 64, 128, 200, 255] {
            bases.push(
                U256::ONE
                    .shift_left(U256::from_u64(shift))
                    .wrapping_add(U256::ONE)
                    .0,
            );
        }
        for _ in 0..8 {
            let odd = operand(&mut state);
            bases.push([odd[0] | 1, odd[1], odd[2], odd[3]]);
            bases.push(operand(&mut state));
        }
        let low_mask = (1u64 << zisk_arm::LOW_BITS) - 1;
        let max = U256::MAX;
        let mut exponents = vec![max, max.shift_right(U256::ONE), U256([0, 0, 0, 1 << 63])];
        for value in [255, 256, 257, low_mask, low_mask + 1, low_mask + 2] {
            exponents.push(U256::from_u64(value));
        }
        for m in 0..=2 * u64::from(zisk_arm::TERMS) + 2 {
            let high = U256::from_u64(m).shift_left(U256::from_u64(zisk_arm::LOW_BITS.into()));
            for low in [0, low_mask, next(&mut state) & low_mask] {
                exponents.push(high.wrapping_add(U256::from_u64(low)));
            }
        }
        for base in &bases {
            for exponent in &exponents {
                assert_eq!(
                    zisk_arm::exp(base, &exponent.0),
                    host_arm::exp(base, &exponent.0),
                    "exp {base:x?} {exponent:x?}"
                );
            }
        }
    }

    /// `test_exp_bench_arithmetic`'s loop, which feeds each result back as the next exponent.
    #[test]
    fn exp_follows_the_benchmark_chains() {
        for value in [3, 5, 7, 11, 13, 136_279_841] {
            let base = [value, 0, 0, 0];
            let mut exponent = base;
            for _ in 0..50 {
                let result = zisk_arm::exp(&base, &exponent);
                assert_eq!(
                    result,
                    host_arm::exp(&base, &exponent),
                    "{value} {exponent:x?}"
                );
                exponent = result;
            }
        }
    }

    #[test]
    fn the_series_divisors_are_exact() {
        assert_eq!(zisk_arm::DIVISORS.len() + 1, zisk_arm::TERMS as usize);
        for (i, (shift, inverse)) in (2..).zip(zisk_arm::DIVISORS) {
            assert_eq!(
                zisk_arm::low_product(&[i, 0, 0, 0], &inverse.unwrap_or(ONE)),
                [1 << shift, 0, 0, 0],
                "{i}"
            );
        }
    }

    #[test]
    fn small_right_shifts_match_u256() {
        let mut state = 0x5f1f_u64;
        for _ in 0..1_000 {
            let word = operand(&mut state);
            for shift in 0..64 {
                assert_eq!(
                    zisk_arm::shift_right_small(&word, shift),
                    U256(word).shift_right(U256::from_u64(shift.into())).0,
                    "{word:x?} >> {shift}"
                );
            }
        }
    }

    /// Random odd bases, half of them within a random power of two of 1 or -1, against random
    /// exponents of every width and of the shapes the series meets: all ones, one bit, around
    /// `2^LOW_BITS`, and the largest `m`.
    #[test]
    fn exp_matches_the_host_arm_on_a_million_random_cases() {
        let mut state = 0x2ad1c_u64;
        let low_bits = u64::from(zisk_arm::LOW_BITS);
        for case in 0..1_000_000u64 {
            let random = U256([
                next(&mut state),
                next(&mut state),
                next(&mut state),
                next(&mut state),
            ]);
            let shift = U256::from_u64(next(&mut state) % 256);
            let base = match case % 4 {
                0 | 1 => random,
                2 => U256::ONE.wrapping_add(random.shift_left(shift)),
                _ => U256::MAX.wrapping_add(random.shift_left(shift)),
            };
            let base = U256([base.0[0] | 1, base.0[1], base.0[2], base.0[3]]);
            let width = next(&mut state) % 257;
            let ones = U256::MAX.shift_right(U256::from_u64(256 - width));
            let random = U256([
                next(&mut state),
                next(&mut state),
                next(&mut state),
                next(&mut state),
            ]);
            let exponent = match case % 5 {
                0 => ones,
                1 => U256::ONE.shift_left(U256::from_u64(width)),
                2 => U256::from_u64(next(&mut state) % 64)
                    .shift_left(U256::from_u64(low_bits))
                    .wrapping_add(U256::from_u64(next(&mut state) % (1 << low_bits))),
                3 => U256::MAX.shift_right(U256::from_u64(next(&mut state) % 3)),
                _ => random.shift_right(U256::from_u64(256 - width)),
            };
            assert_eq!(
                zisk_arm::exp(&base.0, &exponent.0),
                host_arm::exp(&base.0, &exponent.0),
                "exp {base:x?} {exponent:x?}"
            );
        }
    }

    /// `vm/instructions/arithmetic.py:div` and `mod` where both operands fit one limb, the
    /// native path, and where either has one more limb, the hinted one.
    #[test]
    fn one_limb_division_matches_the_host_arm() {
        let mut state = 0xd1f_u64;
        let mut values = vec![
            0,
            1,
            2,
            3,
            7,
            255,
            1 << 32,
            (1 << 32) + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        values.extend((0..20).map(|_| next(&mut state)));
        for &a in &values {
            for &b in &values {
                for (dividend, divisor) in [
                    ([a, 0, 0, 0], [b, 0, 0, 0]),
                    ([a, 1, 0, 0], [b, 0, 0, 0]),
                    ([a, 0, 0, 1 << 63], [b, 0, 0, 0]),
                    ([a, 0, 0, 0], [b, 0, 1, 0]),
                ] {
                    assert_eq!(
                        zisk_arm::div_rem(&dividend, &divisor),
                        host_arm::div_rem(&dividend, &divisor),
                        "divmod {dividend:x?} {divisor:x?}"
                    );
                }
            }
        }
        let small = |value: u64| [value, 0, 0, 0];
        assert_eq!(
            zisk_arm::div_rem(&small(7), &small(2)),
            (small(3), small(1))
        );
        assert_eq!(zisk_arm::div_rem(&small(5), &ZERO), (ZERO, ZERO));
        assert_eq!(
            zisk_arm::div_rem(&small(u64::MAX), &small(u64::MAX)),
            (ONE, ZERO)
        );
    }

    #[test]
    fn zero_divisors_and_moduli_never_reach_the_syscalls() {
        // The models panic on a zero divisor or module, as ziskos does; both arms answer 0.
        let a = [5, 6, 7, 8];
        assert_eq!(zisk_arm::div_rem(&a, &ZERO), (ZERO, ZERO));
        assert_eq!(zisk_arm::add_mod(&a, &a, &ZERO), ZERO);
        assert_eq!(zisk_arm::mul_mod(&a, &a, &ZERO), ZERO);
        assert_eq!(host_arm::div_rem(&a, &ZERO), (ZERO, ZERO));
        assert_eq!(signed_div(&a, &ZERO), ZERO);
        assert_eq!(signed_rem(&a, &ZERO), ZERO);
    }

    #[test]
    fn signed_division_handles_the_minimum() {
        let minimum: Word = [0, 0, 0, 1 << 63];
        let minus_one = U256::MAX.0;
        assert_eq!(signed_div(&minimum, &minus_one), minimum);
        assert_eq!(signed_rem(&minimum, &minus_one), ZERO);
        let minus_seven = U256::from_u64(7).wrapping_neg().0;
        assert_eq!(
            signed_div(&minus_seven, &[2, 0, 0, 0]),
            U256::from_u64(3).wrapping_neg().0
        );
        assert_eq!(signed_rem(&minus_seven, &[2, 0, 0, 0]), minus_one);
        assert_eq!(
            signed_rem(&[7, 0, 0, 0], &U256::from_u64(2).wrapping_neg().0),
            ONE
        );
    }

    #[test]
    fn the_honest_division_hint_passes_its_check() {
        let mut state = 0xd1_u64;
        for _ in 0..5_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            if is_zero(&b) {
                continue;
            }
            let hint = host_arm::div_rem(&a, &b);
            assert_eq!(syscall::checked_division(&a, &b, hint), hint);
        }
    }

    // A dishonest executor: every wrong answer to the `uint256_div` hint halts.

    #[test]
    #[should_panic(expected = "division lemma")]
    fn a_quotient_one_too_large_halts() {
        let (a, b) = ([100, 0, 0, 0], [7, 0, 0, 0]);
        syscall::checked_division(&a, &b, ([15, 0, 0, 0], [0, 0, 0, 0]));
    }

    #[test]
    #[should_panic(expected = "less than the divisor")]
    fn a_remainder_not_below_the_divisor_halts() {
        // 100 = 13 * 7 + 9 holds, but 9 is not a remainder of division by 7.
        let (a, b) = ([100, 0, 0, 0], [7, 0, 0, 0]);
        syscall::checked_division(&a, &b, ([13, 0, 0, 0], [9, 0, 0, 0]));
    }

    #[test]
    #[should_panic(expected = "high part is not zero")]
    fn a_product_that_wraps_past_2_256_halts() {
        // q = 2^255 + 7 and b = 2: q * b = 2^256 + 14, whose low half is 14 = a.
        let (a, b) = ([14, 0, 0, 0], [2, 0, 0, 0]);
        syscall::checked_division(&a, &b, ([7, 0, 0, 1 << 63], ZERO));
    }

    #[test]
    #[should_panic(expected = "division lemma")]
    fn a_swapped_quotient_and_remainder_halts() {
        let (a, b) = ([100, 0, 0, 0], [7, 0, 0, 0]);
        syscall::checked_division(&a, &b, ([2, 0, 0, 0], [14, 0, 0, 0]));
    }

    #[test]
    fn the_syscall_models_agree_with_wide_arithmetic() {
        // (2^256 - 1)^2 + (2^256 - 1) = 2^512 - 2^256: low half 0, high half 2^256 - 1.
        let max = U256::MAX.0;
        assert_eq!(syscall::arith256(&max, &max, &max), (ZERO, max));
        let mut sum = ZERO;
        let mut block = params::Add256 {
            a: &max,
            b: &ONE,
            cin: 1,
            c: &mut sum,
        };
        // SAFETY: the block points to live words.
        let carry = unsafe { syscall::syscall_add256(&mut block) };
        assert_eq!((sum, carry), ([1, 0, 0, 0], 1));
    }

    // Built without the feature too, so `cargo test -p evm` checks the arm the guest ships.
    #[test]
    fn in_place_add_and_sub_match_plain_limbs() {
        let mut state = 0xadd_u64;
        for _ in 0..10_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            for sub in [false, true] {
                let expected = if sub {
                    U256(a).wrapping_sub(U256(b)).0
                } else {
                    U256(a).wrapping_add(U256(b)).0
                };
                let (mut zisk, mut host) = (b, b);
                // SAFETY: live, aligned words.
                unsafe {
                    zisk_arm::add_sub_in_place(&a, &mut zisk, sub);
                    host_arm::add_sub_in_place(&a, &mut host, sub);
                }
                assert_eq!((zisk, host), (expected, expected), "{a:x?} {b:x?} {sub}");
            }
        }
    }

    // The same for the form with a result word of its own, written over a third word and over
    // either operand.
    #[test]
    fn add_and_sub_into_match_plain_limbs() {
        let mut state = 0xadd2_u64;
        for _ in 0..10_000 {
            let (a, b) = (operand(&mut state), operand(&mut state));
            for sub in [false, true] {
                let expected = if sub {
                    U256(a).wrapping_sub(U256(b)).0
                } else {
                    U256(a).wrapping_add(U256(b)).0
                };
                let (mut zisk, mut host) = (ZERO, ZERO);
                let (mut zisk_a, mut host_a) = (a, a);
                let (mut zisk_b, mut host_b) = (b, b);
                let (zisk_a_at, host_a_at) = (&raw mut zisk_a, &raw mut host_a);
                let (zisk_b_at, host_b_at) = (&raw mut zisk_b, &raw mut host_b);
                // SAFETY: live, aligned words; each call's result may be one of its operands.
                unsafe {
                    zisk_arm::add_sub_into(&a, &b, &mut zisk, sub);
                    host_arm::add_sub_into(&a, &b, &mut host, sub);
                    zisk_arm::add_sub_into(zisk_a_at, &b, zisk_a_at, sub);
                    host_arm::add_sub_into(host_a_at, &b, host_a_at, sub);
                    zisk_arm::add_sub_into(&a, zisk_b_at, zisk_b_at, sub);
                    host_arm::add_sub_into(&a, host_b_at, host_b_at, sub);
                }
                assert_eq!([zisk, zisk_a, zisk_b], [expected; 3], "{a:x?} {b:x?} {sub}");
                assert_eq!([host, host_a, host_b], [expected; 3], "{a:x?} {b:x?} {sub}");
            }
        }
    }
}
