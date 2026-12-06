//! MODEXP for a modulus of 49 to 1,024 significant bytes, `zkvm_modexp`'s long path, on ZisK's
//! 256-bit syscalls. Numbers are little-endian 256-bit words; a product takes one
//! `syscall_arith256` (`dh ‖ dl = a·b + c`) and one `syscall_add256` per pair of words, a square
//! about half of that, and each reduction is a quotient and remainder from ziskos's division
//! hint (`fcall_bigint_div`, through `bin/zisk`'s `guest_zisk_bigint_div`), checked before
//! either is used: both within their buffers, r < N, then q·N + r = T exactly. Division with
//! remainder is unique, so such an r is T mod N whatever the hint gave; a hint failing the check
//! halts before any output.
//!
//! An odd modulus with an exponent of 16 bits or more takes Montgomery products instead
//! ([`Montgomery`], CIOS over the same words): no division per product, only one to move the
//! base to Montgomery form (B·R mod N, checked like the others), and every product's syscall
//! parameter blocks preset once per call, so a word of a row costs a carry store and the two
//! syscalls. A two-word modulus takes the product written out ([`Montgomery::multiply2`]).
//! zisklib's `zkvm_modexp` takes odd moduli the same way; the guest calls no library routine that
//! asks an fcall, so this is its own.
//!
//! zisklib's general path does the same products and checks as the plain path here, but converts
//! its operands a byte at a time, allocates and copies on every reduction, and spends about 33
//! steps per `arith256` building its parameters, so its glue costs several times its syscalls.
//! Here every buffer is in a fixed scratch the caller keeps from call to call, sized for
//! EIP-7823's 1,024-byte operands, and nothing is allocated per call.
//!
//! Compiled on the host under `cfg(test)` against models of the syscalls and the hint.

use alloc::boxed::Box;
use core::ptr::addr_of_mut;

use crate::secp256k1::{Arith256, syscall_arith256};

type Word = [u64; 4];

const ZERO: Word = [0; 4];
const ONE: Word = [1, 0, 0, 0];

/// EIP-7823's longest operand, 1,024 bytes, in words.
const MAX: usize = 32;
/// Moduli of up to this many significant bytes take `modexp384`.
const SHORT_BYTES: usize = 48;

/// Exponents of this many bits or more take 2-bit windows, and of [`FOUR_BIT_WINDOWS_FROM`] or
/// more 4-bit ones, as in `modexp384`: a random exponent of `bits` costs about `bits / 2`
/// products in binary, `3 bits / 8 + 2` in 2-bit windows and `15 bits / 64 + 14` in 4-bit ones,
/// on top of the same squares.
const TWO_BIT_WINDOWS_FROM: usize = 16;
const FOUR_BIT_WINDOWS_FROM: usize = 85;

/// An odd modulus takes Montgomery multiplication ([`Montgomery`]) for an exponent of this many
/// bits or more (15 products or more). Below that, its setup (the inverse, one hinted division,
/// the last product by 1) and the CIOS squares' extra arith256 outweigh the divisions it saves:
/// under ziskemu, calls of only a few products cost 24-41% more on Montgomery products.
const MONTGOMERY_FROM_BITS: usize = TWO_BIT_WINDOWS_FROM;

/// Every buffer a call works in, kept by the caller from call to call: 37,088 bytes, allocated
/// once, so the never-freeing heap holds nothing per call.
pub(crate) struct Scratch {
    modulus: [Word; MAX],
    accumulator: [Word; MAX],
    /// A product, or the base before its reduction.
    product: [Word; 2 * MAX],
    divider: Divider,
    /// base^d at entry d - 1, for d from 1 to 15 (times R mod N on the Montgomery path).
    powers: [[Word; MAX]; 15],
    montgomery: Montgomery,
}

/// A reduction's hinted quotient, and q·N + r to check it with the remainder.
struct Divider {
    quotient: [Word; MAX + 1],
    check: [Word; 2 * MAX + 1],
}

impl Scratch {
    /// Zeroed in place: built on the stack first, it would take 23 KB of it for the move.
    pub(crate) fn boxed() -> Box<Self> {
        // SAFETY: all zero is a valid `Scratch`, whose fields are all `u64`s or raw pointers
        // (null until a call presets them).
        unsafe { Box::<Self>::new_zeroed().assume_init() }
    }
}

/// `base ^ exponent mod modulus`, big-endian, written to the end of `out`, which holds zeros and
/// is as long as the modulus operand; `false`, with `out` untouched, for a modulus of 48
/// significant bytes or fewer, or more than 1,024, which this path leaves to others.
pub(crate) fn modexp(
    base: &[u8],
    exponent: &[u8],
    modulus: &[u8],
    out: &mut [u8],
    scratch: &mut Scratch,
) -> bool {
    modexp_routed(base, exponent, modulus, out, scratch, MONTGOMERY_FROM_BITS)
}

/// [`modexp`] with an odd modulus taking Montgomery products from exponents of
/// `montgomery_from_bits` bits, so a test can force either path. The route is decided from the
/// operands' bytes before anything is decoded, so the plain path pays nothing for the
/// Montgomery route.
#[inline(always)]
fn modexp_routed(
    base: &[u8],
    exponent: &[u8],
    modulus: &[u8],
    out: &mut [u8],
    scratch: &mut Scratch,
    montgomery_from_bits: usize,
) -> bool {
    let significant = without_leading_zeros(modulus);
    if significant.len() <= SHORT_BYTES || significant.len() > 32 * MAX {
        return false;
    }
    let exponent = without_leading_zeros(exponent);
    if exponent.is_empty() {
        // x^0 is 1, and the modulus is above 1.
        write(&[ONE], out);
        return true;
    }
    let bits = bit_length(exponent);
    if bits >= montgomery_from_bits && significant.last().is_some_and(|byte| byte & 1 == 1) {
        return montgomery_modexp(base, exponent, bits, significant, out, scratch);
    }
    let Scratch {
        modulus: module,
        accumulator,
        product,
        divider,
        powers,
        ..
    } = scratch;
    let Some(n) = reduce_operands(base, significant, out, module, product, divider, powers) else {
        return true;
    };
    let (Some(module), Some(accumulator)) = (module.get(..n), accumulator.get_mut(..n)) else {
        return false;
    };
    let mut power = Power {
        module,
        accumulator,
        product,
        divider,
        powers,
    };
    if bits >= FOUR_BIT_WINDOWS_FROM {
        power.by_windows::<4>(exponent);
    } else if bits >= TWO_BIT_WINDOWS_FROM {
        power.by_windows::<2>(exponent);
    } else {
        power.by_windows::<1>(exponent);
    }
    write(power.accumulator, out);
    true
}

/// The significant bits of `bytes`, which has no leading zero byte.
#[inline(always)]
fn bit_length(bytes: &[u8]) -> usize {
    let leading = bytes
        .first()
        .map_or(0, |byte| byte.leading_zeros() as usize);
    bytes.len().saturating_mul(8).saturating_sub(leading)
}

/// The modulus decoded into `module` and the base reduced into `powers[0]`: `Some(n)`, N's length
/// in words, or `None` when the result is already in `out`, for a base of 0 or 1 mod N.
#[inline(always)]
fn reduce_operands(
    base: &[u8],
    significant: &[u8],
    out: &mut [u8],
    module: &mut [Word; MAX],
    product: &mut [Word; 2 * MAX],
    divider: &mut Divider,
    powers: &mut [[Word; MAX]; 15],
) -> Option<usize> {
    let n = significant.len().div_ceil(32);
    let module = module.get_mut(..n)?;
    decode(significant, module);
    let base = without_leading_zeros(base);
    let input = product.get_mut(..base.len().div_ceil(32))?;
    let reduced = powers.first_mut().and_then(|entry| entry.get_mut(..n))?;
    decode(base, input);
    divider.reduce(input, module, reduced);
    if is_zero(reduced) {
        return None;
    }
    if reduced.first() == Some(&ONE) && reduced.iter().skip(1).all(|word| *word == ZERO) {
        write(&[ONE], out);
        return None;
    }
    Some(n)
}

/// [`modexp_routed`]'s Montgomery path, for an odd modulus and a nonzero exponent of `bits` bits:
/// the operands as the plain path takes them, then [`montgomery_power`].
#[inline(never)]
fn montgomery_modexp(
    base: &[u8],
    exponent: &[u8],
    bits: usize,
    significant: &[u8],
    out: &mut [u8],
    scratch: &mut Scratch,
) -> bool {
    let Scratch {
        modulus: module,
        product,
        divider,
        powers,
        montgomery,
        ..
    } = scratch;
    let Some(n) = reduce_operands(base, significant, out, module, product, divider, powers) else {
        return true;
    };
    let (Some(module), Some(shifted)) = (module.get(..n), product.get_mut(..2 * n)) else {
        return false;
    };
    montgomery_power(module, shifted, divider, powers, montgomery, exponent, bits);
    write(montgomery.result(n), out);
    true
}

/// The buffers an exponentiation works in, the module and the base's powers set.
struct Power<'a> {
    module: &'a [Word],
    accumulator: &'a mut [Word],
    product: &'a mut [Word; 2 * MAX],
    divider: &'a mut Divider,
    powers: &'a mut [[Word; MAX]; 15],
}

impl Power<'_> {
    /// `accumulator = base ^ exponent mod N` by fixed windows of `W` bits (1, 2 or 4, so a byte
    /// holds whole windows) over base^d for d below 2^W: from the exponent's first nonzero
    /// digit, `W` squares per digit and one product by base^digit unless the digit is 0. The
    /// exponent's first byte is not zero, and `powers[0]` holds the reduced base.
    fn by_windows<const W: u32>(&mut self, exponent: &[u8]) {
        const { assert!(W == 1 || W == 2 || W == 4) };
        let n = self.module.len();
        let entries = (1usize << W) - 1;
        for digit in 1..entries {
            let (done, rest) = self.powers.split_at_mut(digit);
            let (Some(base), Some(previous), Some(next)) =
                (done.first(), done.last(), rest.first_mut())
            else {
                return;
            };
            let (Some(base), Some(previous), Some(next), Some(product)) = (
                base.get(..n),
                previous.get(..n),
                next.get_mut(..n),
                self.product.get_mut(..2 * n),
            ) else {
                return;
            };
            multiply(previous, base, product);
            self.divider.reduce(product, self.module, next);
        }
        let mask = ((1u16 << W) - 1) as u8;
        let mut started = false;
        for byte in exponent {
            // Zero stays zero, and a base sharing every prime factor of an even modulus can
            // reach it; once a byte, so the check costs nothing next to the products.
            if started && is_zero(self.accumulator) {
                return;
            }
            for shift in (0..8 / W).rev() {
                let digit = usize::from((byte >> (shift * W)) & mask);
                if started {
                    for _ in 0..W {
                        self.step(None);
                    }
                    if digit != 0 {
                        self.step(Some(digit - 1));
                    }
                } else if digit != 0 {
                    let Some(entry) = self.powers.get(digit - 1).and_then(|entry| entry.get(..n))
                    else {
                        return;
                    };
                    self.accumulator.copy_from_slice(entry);
                    started = true;
                }
            }
        }
    }

    /// `accumulator = accumulator · base^(entry + 1) mod N`, or its square for `None`.
    fn step(&mut self, entry: Option<usize>) {
        let n = self.module.len();
        let Some(product) = self.product.get_mut(..2 * n) else {
            return;
        };
        match entry {
            None => square(self.accumulator, product),
            Some(entry) => {
                let Some(factor) = self.powers.get(entry).and_then(|power| power.get(..n)) else {
                    return;
                };
                multiply(self.accumulator, factor, product);
            }
        }
        self.divider.reduce(product, self.module, self.accumulator);
    }
}

/// `base ^ exponent mod N` for an odd N of `module.len()` words into `montgomery`'s result, by
/// the windows [`Power::by_windows`] takes, on Montgomery products: the base, reduced in
/// `powers[0]`, is moved to Montgomery form (B·R mod N, R = 2^(256k), by one hinted division of
/// B·R in `shifted`), every product is X·Y·R^-1 mod N, and a last product by 1 leaves the form.
fn montgomery_power(
    module: &[Word],
    shifted: &mut [Word],
    divider: &mut Divider,
    powers: &mut [[Word; MAX]; 15],
    montgomery: &mut Montgomery,
    exponent: &[u8],
    bits: usize,
) {
    let n = module.len();
    let Some(base) = powers.first_mut().and_then(|entry| entry.get_mut(..n)) else {
        return;
    };
    let (low, high) = shifted.split_at_mut(n);
    low.fill(ZERO);
    high.copy_from_slice(base);
    divider.reduce(shifted, module, base);
    // One pointer for the whole exponentiation: the blocks `prepare` presets are derived from it,
    // and no reference to the struct is made until the products are done.
    let this: *mut Montgomery = montgomery;
    // SAFETY: `this` is the only way to the struct until this function returns.
    unsafe {
        Montgomery::prepare(this, module);
        if written_out(n) {
            Montgomery::exponentiate_written_out(this, exponent, bits, powers);
        } else {
            Montgomery::exponentiate::<false>(this, exponent, bits, powers);
        }
    }
}

/// Whether a modulus of `n` words takes the written-out product ([`Montgomery::multiply2`]).
#[cfg(not(test))]
fn written_out(n: usize) -> bool {
    n == 2
}

/// As in the guest, unless a test turned the written-out product off to compare the two.
#[cfg(test)]
fn written_out(n: usize) -> bool {
    n == 2 && tests::written_out_allowed()
}

/// CIOS Montgomery multiplication over 256-bit words (zisklib's `zkvm_modexp` design for odd
/// moduli, reimplemented): `x = x·y·R^-1 mod N`. Per word y_i of y, row 1 adds x·y_i to t and
/// row 2 adds m·N, with m = t_0·(-N^-1) mod 2^256, and shifts t down a word. Each word of a row
/// is one `arith256` (low and high of a·b + t_j) and one `add256` (the low plus the previous
/// word's high and carry), whose parameter blocks are preset once per call, so a word costs a
/// carry store and the two syscalls. A last t - N picks t or t - N.
///
/// Every block points into this struct, which sits in the boxed [`Scratch`] and does not move
/// during a call; the blocks are set by [`Montgomery::prepare`] and read by the syscalls, and the
/// struct is reached only through one raw pointer while they are live (see `prepare`).
pub(crate) struct Montgomery {
    /// The accumulator X, in Montgomery form.
    x: [Word; MAX],
    module: [Word; MAX],
    /// !N, for t - N as t + !N + 1.
    complement: [Word; MAX],
    /// t, words 0..=k+1.
    t: [Word; MAX + 2],
    /// Row 1's high halves: word j's at `high1[j + 1]`; `high1[0]` stays zero.
    high1: [Word; MAX + 1],
    high2: [Word; MAX + 1],
    difference: [Word; MAX],
    /// y_i, copied in per row.
    digit: Word,
    /// m.
    factor: Word,
    /// -N^-1 mod 2^256.
    inverse: Word,
    low: Word,
    discard: Word,
    /// Stays zero.
    zero: Word,
    /// 1 as k words, the last product's other factor.
    one: [Word; MAX],
    row1: [Arith256; MAX],
    sum1: [Add256; MAX + 1],
    row2: [Arith256; MAX],
    sum2: [Add256; MAX + 1],
    subtract: [Add256; MAX],
    factor_block: Arith256,
    /// Row 1 at k = 2, word j of row i: x_j·x_i for a square (rows 0 and 1, with no copy of
    /// x_i) and x_j·y_i for a product (row 2, through `digit`); word 0's low goes straight to t_0.
    rows2: [[Arith256; 2]; 3],
    words: usize,
}

impl Montgomery {
    /// Takes the odd modulus `module` (2 to [`MAX`] words): -N^-1 mod 2^256 by Newton's
    /// iteration, !N, the constant 1, and every block of the rows and of t - N.
    ///
    /// # Safety
    /// `this` points to a live `Montgomery` that nothing else reaches until the products that
    /// follow are done: the blocks hold pointers derived from it.
    unsafe fn prepare(this: *mut Self, module: &[Word]) {
        let k = module.len().clamp(1, MAX);
        // SAFETY: as the function's contract states. The references made here end before any
        // block pointer is derived.
        unsafe {
            let state = &mut *this;
            state.words = k;
            state.module.fill(ZERO);
            state.complement.fill(ZERO);
            state.one.fill(ZERO);
            for ((word, complement), value) in state
                .module
                .iter_mut()
                .zip(&mut state.complement)
                .zip(module)
            {
                *word = *value;
                *complement = value.map(|limb| !limb);
            }
            state.one[0] = ONE;
            state.inverse = negated_inverse(&state.module[0]);
            state.zero = ZERO;
            state.high1.fill(ZERO);
            state.high2.fill(ZERO);
        }
        // SAFETY: every pointer is into `*this`, live for the call.
        unsafe {
            let x = addr_of_mut!((*this).x).cast::<Word>();
            let module = addr_of_mut!((*this).module).cast::<Word>();
            let complement = addr_of_mut!((*this).complement).cast::<Word>();
            let t = addr_of_mut!((*this).t).cast::<Word>();
            let high1 = addr_of_mut!((*this).high1).cast::<Word>();
            let high2 = addr_of_mut!((*this).high2).cast::<Word>();
            let difference = addr_of_mut!((*this).difference).cast::<Word>();
            let digit = addr_of_mut!((*this).digit);
            let factor = addr_of_mut!((*this).factor);
            let low = addr_of_mut!((*this).low);
            let discard = addr_of_mut!((*this).discard);
            let zero = addr_of_mut!((*this).zero);
            let row1 = addr_of_mut!((*this).row1).cast::<Arith256>();
            let sum1 = addr_of_mut!((*this).sum1).cast::<Add256>();
            let row2 = addr_of_mut!((*this).row2).cast::<Arith256>();
            let sum2 = addr_of_mut!((*this).sum2).cast::<Add256>();
            let subtract = addr_of_mut!((*this).subtract).cast::<Add256>();
            for j in 0..k {
                // Row 1, word j: high1[j + 1] ‖ low = x_j·y_i + t_j; t_j = low + high1[j] + c.
                row1.add(j).write(Arith256 {
                    a: x.add(j),
                    b: digit,
                    c: t.add(j),
                    dl: low,
                    dh: high1.add(j + 1),
                });
                sum1.add(j).write(Add256 {
                    a: low,
                    b: high1.add(j),
                    cin: 0,
                    c: t.add(j),
                });
                // Row 2, word j: high2[j + 1] ‖ low = m·N_j + t_j; t_(j-1) = low + high2[j] + c.
                // Word 0's low is zero by the choice of m.
                row2.add(j).write(Arith256 {
                    a: factor,
                    b: module.add(j),
                    c: t.add(j),
                    dl: if j == 0 { discard } else { low },
                    dh: high2.add(j + 1),
                });
                if j > 0 {
                    sum2.add(j).write(Add256 {
                        a: low,
                        b: high2.add(j),
                        cin: 0,
                        c: t.add(j - 1),
                    });
                }
                // t - N, word j: difference_j = t_j + !N_j + c.
                subtract.add(j).write(Add256 {
                    a: t.add(j),
                    b: complement.add(j),
                    cin: 0,
                    c: difference.add(j),
                });
            }
            // Row 1's top: t_k = t_k + high1[k] + c (the carry out is t_(k+1)).
            sum1.add(k).write(Add256 {
                a: t.add(k),
                b: high1.add(k),
                cin: 0,
                c: t.add(k),
            });
            // Row 2's top: t_(k-1) = t_k + high2[k] + c (then t_k = t_(k+1) + the carry out).
            sum2.add(k).write(Add256 {
                a: t.add(k),
                b: high2.add(k),
                cin: 0,
                c: t.add(k - 1),
            });
            // m = t_0·(-N^-1) mod 2^256.
            addr_of_mut!((*this).factor_block).write(Arith256 {
                a: t,
                b: addr_of_mut!((*this).inverse),
                c: zero,
                dl: factor,
                dh: discard,
            });
        }
    }

    /// `x = x·y·R^-1 mod N` for `y` of k words below N (`x` itself for a square: y's words are
    /// read at the start of each row, and x is written only after the last).
    ///
    /// # Safety
    /// `this` is the pointer [`Montgomery::prepare`] set the blocks up from, and nothing else
    /// reaches the struct during the call; `y` points to k readable words, none of them in `t`,
    /// `difference`, the high halves or the single words the rows write.
    unsafe fn multiply(this: *mut Self, y: *const Word) {
        // SAFETY: as the function's contract states; every block points into `*this`, and each
        // syscall reads its operands before it writes its outputs (see `add_row`).
        unsafe {
            let k = (*this).words;
            let t = addr_of_mut!((*this).t).cast::<Word>();
            let digit = addr_of_mut!((*this).digit);
            let row1 = addr_of_mut!((*this).row1).cast::<Arith256>();
            let sum1 = addr_of_mut!((*this).sum1).cast::<Add256>();
            let row2 = addr_of_mut!((*this).row2).cast::<Arith256>();
            let sum2 = addr_of_mut!((*this).sum2).cast::<Add256>();
            let factor_block = addr_of_mut!((*this).factor_block);
            core::ptr::write_bytes(t, 0, k + 2);
            for i in 0..k {
                digit.write(y.add(i).read());
                let mut carry = 0;
                for j in 0..k {
                    syscall_arith256(row1.add(j));
                    let sum = sum1.add(j);
                    (*sum).cin = carry;
                    carry = syscall::syscall_add256(sum);
                }
                let top = sum1.add(k);
                (*top).cin = carry;
                let above = syscall::syscall_add256(top);
                #[cfg(test)]
                tests::count_above(above == 1);
                syscall_arith256(factor_block);
                syscall_arith256(row2);
                let mut carry = 0;
                for j in 1..k {
                    syscall_arith256(row2.add(j));
                    let sum = sum2.add(j);
                    (*sum).cin = carry;
                    carry = syscall::syscall_add256(sum);
                }
                let top = sum2.add(k);
                (*top).cin = carry;
                let carry = syscall::syscall_add256(top);
                // t_k = t_(k+1) + carry, at most 1 (t stays below 2N).
                t.add(k).write([above + carry, 0, 0, 0]);
            }
            let subtract = addr_of_mut!((*this).subtract).cast::<Add256>();
            let mut carry = 1;
            for j in 0..k {
                let sum = subtract.add(j);
                (*sum).cin = carry;
                carry = syscall::syscall_add256(sum);
            }
            // t ≥ N when it reaches R (t_k), or when t - N does not borrow.
            #[cfg(test)]
            tests::count(t.add(k).read() != ZERO, carry == 1);
            let source = if t.add(k).read() != ZERO || carry == 1 {
                addr_of_mut!((*this).difference).cast::<Word>()
            } else {
                t
            };
            core::ptr::copy_nonoverlapping(source, addr_of_mut!((*this).x).cast::<Word>(), k);
        }
    }

    /// [`Montgomery::multiply`] written out for k = 2, where its loops, pointer steps and per-row
    /// setup cost more than its syscalls: row 1 through `rows2`, whose word 0 writes its low to
    /// t_0 (the general product's add256 there only copies it, high1[0] and its carry being 0),
    /// and a square reading x_i where it lies instead of copying it; then the general blocks in the
    /// same order, a carry stored only where it can be 1 (each chain's first `cin` is preset: 0 in
    /// the rows by `prepare`, 1 in t - N by [`Montgomery::exponentiate_written_out`]). `y` is
    /// unused for a square.
    ///
    /// # Safety
    /// As [`Montgomery::multiply`], with k = 2.
    #[inline(always)]
    unsafe fn multiply2<const SQUARE: bool>(this: *mut Self, y: *const Word) {
        // SAFETY: as the function's contract states; every block points into `*this`, and each
        // syscall reads its operands before it writes its outputs (see `add_row`).
        unsafe {
            #[cfg(test)]
            tests::count_written_out();
            let t = addr_of_mut!((*this).t).cast::<Word>();
            let digit = addr_of_mut!((*this).digit);
            let sum1 = addr_of_mut!((*this).sum1).cast::<Add256>();
            let row2 = addr_of_mut!((*this).row2).cast::<Arith256>();
            let sum2 = addr_of_mut!((*this).sum2).cast::<Add256>();
            let factor_block = addr_of_mut!((*this).factor_block);
            let rows2 = addr_of_mut!((*this).rows2).cast::<Arith256>();
            core::ptr::write_bytes(t, 0, 4);
            for i in 0..2 {
                let first = if SQUARE {
                    rows2.add(2 * i)
                } else {
                    digit.write(y.add(i).read());
                    rows2.add(4)
                };
                syscall_arith256(first);
                syscall_arith256(first.add(1));
                let carry = syscall::syscall_add256(sum1.add(1));
                (*sum1.add(2)).cin = carry;
                let above = syscall::syscall_add256(sum1.add(2));
                #[cfg(test)]
                tests::count_above(above == 1);
                syscall_arith256(factor_block);
                syscall_arith256(row2);
                syscall_arith256(row2.add(1));
                let carry = syscall::syscall_add256(sum2.add(1));
                (*sum2.add(2)).cin = carry;
                let carry = syscall::syscall_add256(sum2.add(2));
                t.add(2).write([above + carry, 0, 0, 0]);
            }
            let subtract = addr_of_mut!((*this).subtract).cast::<Add256>();
            let carry = syscall::syscall_add256(subtract);
            (*subtract.add(1)).cin = carry;
            let carry = syscall::syscall_add256(subtract.add(1));
            // t_2 is at most 1 and its other limbs zero, as written above.
            let top = (*t.add(2))[0];
            #[cfg(test)]
            tests::count(top != 0, carry == 1);
            let source = if top != 0 || carry == 1 {
                addr_of_mut!((*this).difference).cast::<Word>()
            } else {
                t
            };
            core::ptr::copy_nonoverlapping(source, addr_of_mut!((*this).x).cast::<Word>(), 2);
        }
    }

    /// A square of x: [`Montgomery::multiply2`] when `TWO` (k = 2), else [`Montgomery::multiply`].
    ///
    /// # Safety
    /// As [`Montgomery::multiply`].
    #[inline(always)]
    unsafe fn square<const TWO: bool>(this: *mut Self) {
        // SAFETY: as the function's contract states.
        unsafe {
            if TWO {
                Self::multiply2::<true>(this, core::ptr::null());
            } else {
                Self::multiply(this, addr_of_mut!((*this).x).cast::<Word>());
            }
        }
    }

    /// A product of x by `y`: [`Montgomery::multiply2`] when `TWO` (k = 2), else
    /// [`Montgomery::multiply`].
    ///
    /// # Safety
    /// As [`Montgomery::multiply`].
    #[inline(always)]
    unsafe fn product<const TWO: bool>(this: *mut Self, y: *const Word) {
        // SAFETY: as the function's contract states.
        unsafe {
            if TWO {
                Self::multiply2::<false>(this, y);
            } else {
                Self::multiply(this, y);
            }
        }
    }

    /// `x = base^exponent·R mod N` from `powers[0] = B·R mod N`, by fixed windows of `W` bits as
    /// [`Power::by_windows`]: the table of B^d·R first, then from the exponent's first nonzero
    /// digit `W` squares per digit and one product by the table unless the digit is 0.
    ///
    /// # Safety
    /// As [`Montgomery::multiply`].
    unsafe fn by_windows<const W: u32, const TWO: bool>(
        this: *mut Self,
        exponent: &[u8],
        powers: &mut [[Word; MAX]; 15],
    ) {
        const { assert!(W == 1 || W == 2 || W == 4) };
        let entries = (1usize << W) - 1;
        let table: *mut [Word; MAX] = powers.as_mut_ptr();
        // SAFETY: as the function's contract states; `table` is the only way to the powers, whose
        // entries the products read and never write, each of `MAX >= k` words.
        unsafe {
            let k = (*this).words;
            let x = addr_of_mut!((*this).x).cast::<Word>();
            for digit in 1..entries {
                core::ptr::copy_nonoverlapping(table.add(digit - 1).cast::<Word>(), x, k);
                Self::product::<TWO>(this, table.cast::<Word>());
                core::ptr::copy_nonoverlapping(x, table.add(digit).cast::<Word>(), k);
            }
            let mask = ((1u16 << W) - 1) as u8;
            let mut started = false;
            for byte in exponent {
                // Zero stays zero; once a byte, as on the plain path.
                if started && (0..k).all(|word| x.add(word).read() == ZERO) {
                    return;
                }
                for shift in (0..8 / W).rev() {
                    let digit = usize::from((byte >> (shift * W)) & mask);
                    if started {
                        for _ in 0..W {
                            Self::square::<TWO>(this);
                        }
                        if digit != 0 {
                            Self::product::<TWO>(this, table.add(digit - 1).cast::<Word>());
                        }
                    } else if digit != 0 {
                        core::ptr::copy_nonoverlapping(table.add(digit - 1).cast::<Word>(), x, k);
                        started = true;
                    }
                }
            }
        }
    }

    /// [`Montgomery::exponentiate`] on the written-out product, for k = 2: its own blocks set
    /// first (`rows2`, and t - N's first carry, which no product stores here). Out of line, so it
    /// does not change the general path's code.
    ///
    /// # Safety
    /// As [`Montgomery::multiply`], with k = 2.
    #[inline(never)]
    unsafe fn exponentiate_written_out(
        this: *mut Self,
        exponent: &[u8],
        bits: usize,
        powers: &mut [[Word; MAX]; 15],
    ) {
        // SAFETY: as the function's contract states; every pointer is into `*this`.
        unsafe {
            let x = addr_of_mut!((*this).x).cast::<Word>();
            let t = addr_of_mut!((*this).t).cast::<Word>();
            let digit = addr_of_mut!((*this).digit);
            let low = addr_of_mut!((*this).low);
            let high1 = addr_of_mut!((*this).high1).cast::<Word>();
            let rows2 = addr_of_mut!((*this).rows2).cast::<Arith256>();
            // Row 1, row r and word j: as `row1`, with x_r for y_i in a square's rows 0 and 1.
            // Word 0 adds no high half and no carry (high1[0] is zero), so its low is t_0 itself:
            // the general product's first add256 only copies it.
            for r in 0..3 {
                let factor = if r < 2 { x.add(r) } else { digit };
                for j in 0..2 {
                    rows2.add(2 * r + j).write(Arith256 {
                        a: x.add(j),
                        b: factor,
                        c: t.add(j),
                        dl: if j == 0 { t } else { low },
                        dh: high1.add(j + 1),
                    });
                }
            }
            (*addr_of_mut!((*this).subtract).cast::<Add256>()).cin = 1;
            Self::exponentiate::<true>(this, exponent, bits, powers);
        }
    }

    /// The windows for `bits`, then the last product by 1.
    ///
    /// # Safety
    /// As [`Montgomery::multiply`], with k = 2 when `TWO`.
    unsafe fn exponentiate<const TWO: bool>(
        this: *mut Self,
        exponent: &[u8],
        bits: usize,
        powers: &mut [[Word; MAX]; 15],
    ) {
        // SAFETY: as the function's contract states.
        unsafe {
            if bits >= FOUR_BIT_WINDOWS_FROM {
                Self::by_windows::<4, TWO>(this, exponent, powers);
            } else if bits >= TWO_BIT_WINDOWS_FROM {
                Self::by_windows::<2, TWO>(this, exponent, powers);
            } else {
                Self::by_windows::<1, TWO>(this, exponent, powers);
            }
            Self::leave::<TWO>(this);
        }
    }

    /// Leaves Montgomery form: `x = x·1·R^-1 mod N`.
    ///
    /// # Safety
    /// As [`Montgomery::multiply`].
    unsafe fn leave<const TWO: bool>(this: *mut Self) {
        // SAFETY: as the function's contract states; `one` is never written by a product.
        unsafe { Self::product::<TWO>(this, addr_of_mut!((*this).one).cast::<Word>()) };
    }

    /// The result, `x`'s k words.
    fn result(&self, n: usize) -> &[Word] {
        self.x.get(..n).unwrap_or_default()
    }
}

/// -n^-1 mod 2^256 for an odd `n`: n is its own inverse mod 8, and each step of Newton's
/// iteration, inv·(2 - n·inv), doubles the bits that hold (3, 6, ..., 384 after seven).
fn negated_inverse(n: &Word) -> Word {
    let mut inverse = *n;
    let (mut product, mut high) = (ZERO, ZERO);
    for _ in 0..7 {
        arith256(n, &inverse, &ZERO, &mut product, &mut high);
        // 2 - n·inv mod 2^256 = !(n·inv) + 3.
        let mut step = product.map(|limb| !limb);
        add256_in_place(&mut step, &[3, 0, 0, 0], 0);
        let previous = inverse;
        arith256(&previous, &step, &ZERO, &mut inverse, &mut high);
    }
    let mut negated = inverse.map(|limb| !limb);
    add256_in_place(&mut negated, &ZERO, 1);
    negated
}

impl Divider {
    /// `out = t mod N`, `out` as long as N: `t` itself when shorter than N or below it, else
    /// the hinted remainder once it passes [`division_holds`]; a hint that fails halts.
    fn reduce(&mut self, t: &[Word], module: &[Word], out: &mut [Word]) {
        let n = module.len();
        if t.len() < n || (t.len() == n && below(t, module)) {
            out.fill(ZERO);
            for (word, value) in out.iter_mut().zip(t) {
                *word = *value;
            }
            return;
        }
        let quotient_words = t.len() + 1 - n;
        let Some(quotient) = self.quotient.get_mut(..quotient_words) else {
            halt()
        };
        let mut lengths = [0usize; 2];
        // The remainder lands in `out` itself, which no longer holds anything this reads.
        // SAFETY: each buffer is live and as long as the length given with it, in u64 limbs.
        unsafe {
            syscall::guest_zisk_bigint_div(
                t.as_flattened().as_ptr(),
                4 * t.len(),
                module.as_flattened().as_ptr(),
                4 * n,
                quotient.as_flattened_mut().as_mut_ptr(),
                4 * quotient_words,
                out.as_flattened_mut().as_mut_ptr(),
                4 * n,
                lengths.as_mut_ptr(),
            )
        };
        // The hint writes as many limbs as it reports; the rest of each buffer still holds an
        // earlier call's, so it is zeroed before the check reads it.
        let [quotient_limbs, remainder_limbs] = lengths;
        let (Some(quotient_rest), Some(remainder_rest)) = (
            quotient.as_flattened_mut().get_mut(quotient_limbs..),
            out.as_flattened_mut().get_mut(remainder_limbs..),
        ) else {
            halt()
        };
        quotient_rest.fill(0);
        remainder_rest.fill(0);
        if !division_holds(t, module, quotient, out, lengths, &mut self.check) {
            halt();
        }
    }
}

/// Whether a hinted quotient and remainder of `t` by `module` are the true ones: their lengths
/// within their buffers (which held zeros beyond what the hint wrote), r < N, and q·N + r = t,
/// computed in full. Then r = t mod N, by Euclid's lemma.
fn division_holds(
    t: &[Word],
    module: &[Word],
    quotient: &[Word],
    remainder: &[Word],
    lengths: [usize; 2],
    check: &mut [Word; 2 * MAX + 1],
) -> bool {
    let [quotient_limbs, remainder_limbs] = lengths;
    if quotient_limbs > 4 * quotient.len() || remainder_limbs > 4 * remainder.len() {
        return false;
    }
    if remainder.len() != module.len() || !below(remainder, module) {
        return false;
    }
    let Some(check) = check.get_mut(..quotient.len() + module.len()) else {
        return false;
    };
    multiply(quotient, module, check);
    let mut carry = 0;
    for (index, word) in check.iter_mut().enumerate() {
        let addend = remainder.get(index).copied().unwrap_or(ZERO);
        if index >= remainder.len() && carry == 0 {
            break;
        }
        carry = add256_in_place(word, &addend, carry);
    }
    carry == 0 && equal(check, t)
}

#[cold]
#[inline(never)]
fn halt() -> ! {
    panic!("MODEXP's division hint failed its check");
}

/// `out = a·b`, `out` as long as both: one row per word of `a`, each word of the row
/// `out[i + j] = a_i·b_j + out[i + j]` with the previous word's high half added as it goes.
fn multiply(a: &[Word], b: &[Word], out: &mut [Word]) {
    out.fill(ZERO);
    for (index, word) in a.iter().enumerate() {
        if *word == ZERO {
            continue;
        }
        let Some(row) = out.get_mut(index..index + b.len() + 1) else {
            return;
        };
        add_row(word, b, row);
    }
}

/// `out = a²`, `out` twice as long: the products of distinct words once, doubled, then each
/// word's square, about half of [`multiply`]'s syscalls.
fn square(a: &[Word], out: &mut [Word]) {
    out.fill(ZERO);
    for (index, word) in a.iter().enumerate() {
        let rest = a.get(index + 1..).unwrap_or_default();
        if rest.is_empty() || *word == ZERO {
            continue;
        }
        let Some(row) = out.get_mut(2 * index + 1..index + a.len() + 1) else {
            return;
        };
        add_row(word, rest, row);
    }
    // Doubled in place, as `add_row` sums.
    let mut carry = 0;
    for word in out.iter_mut() {
        let word: *mut Word = word;
        carry = add256_in_place(word, word, carry);
    }
    let mut carry = 0;
    let (mut low, mut high) = (ZERO, ZERO);
    for (word, pair) in a.iter().zip(out.chunks_exact_mut(2)) {
        arith256(word, word, &ZERO, &mut low, &mut high);
        if let [first, second] = pair {
            carry = add256_in_place(first, &low, carry);
            carry = add256_in_place(second, &high, carry);
        }
    }
}

/// `sum += addend + carry` in place, the carry out returned (see `add_row`).
#[inline(always)]
fn add256_in_place(sum: *mut Word, addend: *const Word, carry: u64) -> u64 {
    // SAFETY: live operands, written only after they are read.
    unsafe {
        syscall::syscall_add256(&mut Add256 {
            a: sum,
            b: addend,
            cin: carry,
            c: sum,
        })
    }
}

/// `row += a·b` for a row one word longer than `b`, whose last word is zero: each word
/// `a·b_j + row_j`, plus the previous word's high half and carry. The low half lands over
/// `row_j` and the sum is taken in place: every implementation of `arith256` and `add256` reads
/// its operands before it writes them, ziskemu's (`opc_arith256` and `opc_add256` load all of
/// them first), the assembly emulator's (lib-c's `Arith256` converts all three to integers
/// first, `Add256` reads each limb before storing it) and the proof's memory trace (reads at
/// memory step 2 of the call, writes at 3, `MemBusHelpers`), as `modexp384` relies on for
/// `arith256_mod`. The high halves alternate between two words, so none is copied.
fn add_row(a: &Word, b: &[Word], row: &mut [Word]) {
    let Some((top, cells)) = row.split_last_mut() else {
        return;
    };
    let top: *mut Word = top;
    let mut highs = [ZERO; 2];
    let highs = highs.as_mut_ptr();
    let mut product = Arith256 {
        a,
        b: a,
        c: top,
        dl: top,
        dh: highs,
    };
    let mut sum = Add256 {
        a: top,
        b: highs,
        cin: 0,
        c: top,
    };
    let mut carry = 0;
    let mut current = 0;
    for (cell, factor) in cells.iter_mut().zip(b) {
        let cell: *mut Word = cell;
        // SAFETY: `current` is 0 or 1, inside the two highs.
        let (high, previous) = unsafe { (highs.add(current), highs.add(current ^ 1)) };
        product.b = factor;
        product.c = cell;
        product.dl = cell;
        product.dh = high;
        // SAFETY: live operands, written only after they are read.
        unsafe { syscall_arith256(&mut product) };
        sum.a = cell;
        sum.b = previous;
        sum.cin = carry;
        sum.c = cell;
        // SAFETY: as above.
        carry = unsafe { syscall::syscall_add256(&mut sum) };
        current ^= 1;
    }
    // SAFETY: as above.
    sum.a = unsafe { highs.add(current ^ 1) };
    sum.b = &ZERO;
    sum.cin = carry;
    sum.c = top;
    // SAFETY: as above.
    unsafe { syscall::syscall_add256(&mut sum) };
}

/// `dh ‖ dl = a·b + c`.
#[inline(always)]
fn arith256(a: &Word, b: &Word, c: &Word, low: &mut Word, high: &mut Word) {
    // SAFETY: five live operands; the outputs are distinct from the inputs.
    unsafe {
        syscall_arith256(&mut Arith256 {
            a,
            b,
            c,
            dl: low,
            dh: high,
        })
    };
}

/// ziskos's `SyscallAdd256Params`: `cout ‖ c = a + b + cin`.
#[repr(C)]
struct Add256 {
    a: *const Word,
    b: *const Word,
    cin: u64,
    c: *mut Word,
}

/// `a < b` for numbers of the same length, from the top word.
fn below(a: &[Word], b: &[Word]) -> bool {
    for (a, b) in a.iter().zip(b).rev() {
        for (a, b) in a.iter().zip(b).rev() {
            if a != b {
                return a < b;
            }
        }
    }
    false
}

/// `a = b` as numbers, the shorter one read with zeros above it.
fn equal(a: &[Word], b: &[Word]) -> bool {
    (0..a.len().max(b.len()))
        .all(|index| a.get(index).unwrap_or(&ZERO) == b.get(index).unwrap_or(&ZERO))
}

fn is_zero(value: &[Word]) -> bool {
    value.iter().all(|word| *word == ZERO)
}

fn without_leading_zeros(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|byte| *byte != 0) {
        Some(first) => bytes.get(first..).unwrap_or_default(),
        None => &[],
    }
}

/// Big-endian bytes as words, a u64 limb at a time below the top partial one. `words` is long
/// enough for them.
fn decode(bytes: &[u8], words: &mut [Word]) {
    words.fill(ZERO);
    let limbs = words.as_flattened_mut();
    let (head, chunks) = bytes.as_rchunks::<8>();
    for (limb, chunk) in limbs.iter_mut().zip(chunks.iter().rev()) {
        *limb = u64::from_be_bytes(*chunk);
    }
    if let Some(limb) = limbs.get_mut(chunks.len()) {
        *limb = head
            .iter()
            .fold(0, |value, byte| (value << 8) | u64::from(*byte));
    }
}

/// `value`'s big-endian bytes at the end of `out`, a u64 limb at a time: `value` is below the
/// modulus, so its significant bytes fit in `out`, and the limbs above `out` are zero.
fn write(value: &[Word], out: &mut [u8]) {
    let mut limbs = value.as_flattened().iter();
    let (head, chunks) = out.as_rchunks_mut::<8>();
    for chunk in chunks.iter_mut().rev() {
        let Some(limb) = limbs.next() else {
            return;
        };
        *chunk = limb.to_be_bytes();
    }
    if let Some(limb) = limbs.next() {
        let bytes = limb.to_be_bytes();
        head.copy_from_slice(bytes.get(8 - head.len()..).unwrap_or_default());
    }
}

/// ziskos's C symbols, linked by `bin/zisk`, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        pub fn syscall_add256(params: *mut super::Add256) -> u64;
        /// `bin/zisk`'s wrapper of ziskos's `fcall_bigint_div`: `a = q·b + r` as the executor
        /// computes it, unchecked, q and r written as little-endian limbs (at most
        /// `quotient_len` and `remainder_len` of them, halting past that) and their lengths to
        /// `lengths[0]` and `lengths[1]`.
        pub fn guest_zisk_bigint_div(
            a: *const u64,
            a_len: usize,
            b: *const u64,
            b_len: usize,
            quotient: *mut u64,
            quotient_len: usize,
            remainder: *mut u64,
            remainder_len: usize,
            lengths: *mut usize,
        );
    }
}

/// What the syscall and the hint give, so the ZisK arm runs on the host in tests. A test can
/// set [`syscall::CORRUPT`] to tamper with the next hints, as a dishonest executor would.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use std::cell::Cell;

    use super::{Add256, Word};
    use crate::host::bigint;

    /// Applied to each hint's quotient, remainder and lengths before the guest reads them.
    pub type Corruption = fn(&mut [u64], &mut [u64], &mut [usize; 2]);

    std::thread_local! {
        pub static CORRUPT: Cell<Option<Corruption>> = const { Cell::new(None) };
    }

    pub unsafe fn syscall_add256(params: *mut Add256) -> u64 {
        // SAFETY: the caller passes a block of live operands.
        let (a, b, carry) = unsafe { (*(*params).a, *(*params).b, (*params).cin) };
        let mut sum: Word = [0; 4];
        let mut carry = u128::from(carry);
        for ((out, a), b) in sum.iter_mut().zip(a).zip(b) {
            let total = u128::from(a) + u128::from(b) + carry;
            *out = total as u64;
            carry = total >> 64;
        }
        // SAFETY: as above.
        unsafe { *(*params).c = sum };
        carry as u64
    }

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn guest_zisk_bigint_div(
        a: *const u64,
        a_len: usize,
        b: *const u64,
        b_len: usize,
        quotient: *mut u64,
        quotient_len: usize,
        remainder: *mut u64,
        remainder_len: usize,
        lengths: *mut usize,
    ) {
        // SAFETY: the caller passes buffers as long as their lengths.
        let (a, b, quotient, remainder) = unsafe {
            (
                core::slice::from_raw_parts(a, a_len),
                core::slice::from_raw_parts(b, b_len),
                core::slice::from_raw_parts_mut(quotient, quotient_len),
                core::slice::from_raw_parts_mut(remainder, remainder_len),
            )
        };
        let (q, r) = bigint::div_rem(a, b);
        // zisklib's fcall rounds each length up to whole 256-bit words.
        let padded = |limbs: usize| limbs.div_ceil(4).max(1) * 4;
        let mut found = [padded(q.len()), padded(r.len())];
        assert!(
            found[0] <= quotient.len() && found[1] <= remainder.len(),
            "the hint's buffers are too short"
        );
        for (out, limb) in quotient
            .iter_mut()
            .zip(q.iter().chain(core::iter::repeat(&0)))
        {
            *out = *limb;
        }
        for (out, limb) in remainder
            .iter_mut()
            .zip(r.iter().chain(core::iter::repeat(&0)))
        {
            *out = *limb;
        }
        if let Some(corrupt) = CORRUPT.get() {
            corrupt(quotient, remainder, &mut found);
        }
        // SAFETY: the caller passes two writable lengths.
        unsafe {
            *lengths = found[0];
            *lengths.add(1) = found[1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::bigint;

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn random_bytes(state: &mut u64, length: usize) -> Vec<u8> {
        (0..length).map(|_| next(state) as u8).collect()
    }

    /// `significant` bytes whose first is not zero, behind `zeros` zero bytes; odd or even.
    fn modulus_of(state: &mut u64, zeros: usize, significant: usize, odd: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; zeros];
        bytes.extend(random_bytes(state, significant));
        if let Some(top) = bytes.get_mut(zeros) {
            *top |= 0x40;
        }
        if let Some(low) = bytes.last_mut() {
            *low = if odd { *low | 1 } else { *low & !1 };
        }
        bytes
    }

    fn ours(base: &[u8], exponent: &[u8], modulus: &[u8], scratch: &mut Scratch) -> Vec<u8> {
        let mut out = vec![0u8; modulus.len()];
        assert!(
            modexp(base, exponent, modulus, &mut out, scratch),
            "a long-path modulus"
        );
        out
    }

    fn check(base: &[u8], exponent: &[u8], modulus: &[u8], scratch: &mut Scratch) {
        let expected = bigint::modexp(base, exponent, modulus);
        assert_eq!(
            ours(base, exponent, modulus, scratch),
            expected,
            "base {} exponent {} modulus {}",
            primitives::hex::encode(base),
            primitives::hex::encode(exponent),
            primitives::hex::encode(modulus)
        );
    }

    /// Exponents of exactly `bits` bits: all ones, random, the top bit alone, and the top and
    /// bottom bits.
    fn exponents_of(state: &mut u64, bits: usize) -> [Vec<u8>; 4] {
        let length = bits.div_ceil(8);
        let top = 1u8 << ((bits - 1) % 8);
        let mask = top | (top - 1);
        let mut all_ones = vec![0xff; length];
        all_ones[0] = mask;
        let mut random = random_bytes(state, length);
        random[0] = (random[0] & mask) | top;
        let mut top_only = vec![0; length];
        top_only[0] = top;
        let mut ends = top_only.clone();
        if let Some(low) = ends.last_mut() {
            *low |= 1;
        }
        [all_ones, random, top_only, ends]
    }

    #[test]
    fn the_path_takes_moduli_of_49_to_1024_significant_bytes() {
        let mut scratch = Scratch::boxed();
        let mut state = 0x1_u64;
        for (significant, taken) in [
            (1, false),
            (32, false),
            (48, false),
            (49, true),
            (1024, true),
        ] {
            for zeros in [0, 3] {
                if zeros + significant > 1024 + 3 {
                    continue;
                }
                let modulus = modulus_of(&mut state, zeros, significant, true);
                let mut out = vec![0u8; modulus.len()];
                assert_eq!(
                    modexp(&[3], &[5], &modulus, &mut out, &mut scratch),
                    taken,
                    "{significant} bytes"
                );
                if !taken {
                    assert!(out.iter().all(|byte| *byte == 0));
                }
            }
        }
    }

    /// Every operand shape around the path's edges, odd and even moduli of 49 to 1,024 bytes.
    #[test]
    fn edge_cases_match_the_host_arm() {
        let mut scratch = Scratch::boxed();
        let mut state = 0x2_u64;
        for significant in [
            49, 63, 64, 65, 96, 127, 128, 129, 200, 256, 257, 512, 715, 1024,
        ] {
            for odd in [true, false] {
                let modulus = modulus_of(&mut state, 0, significant, odd);
                let value = bigint::from_be_bytes(&modulus);
                let mut below = value.clone();
                below[0] = below[0].wrapping_sub(1);
                let mut above = value.clone();
                above[0] = above[0].wrapping_add(1);
                let be = |value: &[u64]| bigint::to_be_bytes(value, value.len() * 8);
                let bases: Vec<Vec<u8>> = vec![
                    vec![],
                    vec![0],
                    vec![1],
                    vec![2],
                    modulus.clone(),
                    be(&below),
                    be(&above),
                    be(&bigint::mul(&value, &[2])),
                    be(&bigint::mul(&value, &value)),
                    [vec![0; 50], modulus.clone()].concat(),
                    random_bytes(&mut state, significant),
                    random_bytes(&mut state, 1024),
                ];
                let mut exponents: Vec<Vec<u8>> = vec![
                    vec![],
                    vec![0],
                    vec![0; 40],
                    vec![1],
                    vec![2],
                    vec![3],
                    vec![0x01, 0x00, 0x01],
                ];
                if significant <= 128 {
                    for bits in [15, 16, 17, 84, 85, 86, 512] {
                        exponents.extend(exponents_of(&mut state, bits));
                    }
                }
                for modulus in [modulus.clone(), [vec![0; 3], modulus].concat()] {
                    for base in &bases {
                        for exponent in &exponents {
                            check(base, exponent, &modulus, &mut scratch);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn random_operands_match_the_host_arm() {
        let mut scratch = Scratch::boxed();
        let mut state = 0x3_u64;
        for case in 0..400usize {
            let significant = 49 + (next(&mut state) as usize % 976);
            let zeros = [0, 0, 1, 31][case % 4].min(1024 - significant);
            let modulus = modulus_of(&mut state, zeros, significant, case % 3 != 0);
            let base_length = next(&mut state) as usize % 1025;
            let base = random_bytes(&mut state, base_length);
            let exponent_length = [1, 2, 3, 8, 32][case % 5];
            let exponent = random_bytes(&mut state, exponent_length);
            check(&base, &exponent, &modulus, &mut scratch);
        }
    }

    #[test]
    fn a_power_that_reaches_zero_stays_zero() {
        let mut scratch = Scratch::boxed();
        // 2^256 squared and squared again is 2^1024, zero modulo 2^520; an odd base never is.
        let mut modulus = vec![0x01];
        modulus.extend(vec![0u8; 65]);
        let mut base = vec![0x01];
        base.extend(vec![0u8; 32]);
        assert_eq!(
            ours(&base, &[0x02, 0x00, 0xff], &modulus, &mut scratch),
            vec![0; 66]
        );
        check(&base, &[0x02, 0x00, 0xff], &modulus, &mut scratch);
        check(&[3], &[0x02, 0x00, 0xff], &modulus, &mut scratch);
    }

    /// The products and squares against the host's, at every length the path uses.
    #[test]
    fn products_and_squares_match_the_host() {
        let mut state = 0x4_u64;
        for length in 1..=MAX {
            let words = |state: &mut u64| -> Vec<Word> {
                (0..length)
                    .map(|_| [next(state), next(state), next(state), next(state)])
                    .collect()
            };
            let (a, b) = (words(&mut state), words(&mut state));
            let all_ones = vec![[u64::MAX; 4]; length];
            for (a, b) in [(&a, &b), (&all_ones, &all_ones), (&a, &a)] {
                let mut out = vec![ZERO; 2 * length];
                multiply(a, b, &mut out);
                let mut expected = bigint::mul(a.as_flattened(), b.as_flattened());
                expected.resize(8 * length, 0);
                assert_eq!(out.as_flattened(), &expected[..], "{length} words");
                square(a, &mut out);
                let mut expected = bigint::mul(a.as_flattened(), a.as_flattened());
                expected.resize(8 * length, 0);
                assert_eq!(out.as_flattened(), &expected[..], "{length} words squared");
            }
        }
    }

    fn with_corruption(corruption: syscall::Corruption, run: impl FnOnce()) {
        syscall::CORRUPT.set(Some(corruption));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        syscall::CORRUPT.set(None);
        let error = result.expect_err("a wrong hint halts");
        let message = error
            .downcast_ref::<&str>()
            .map(|message| message.to_string())
            .or_else(|| error.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            message.contains("division hint failed its check"),
            "{message}"
        );
    }

    /// A hint off by one in q or in r, one with r at or above N (q one lower, so q·N + r still
    /// holds), and one claiming more limbs than its buffers hold: each halts, through
    /// `modexp`, and fails the check on its own.
    #[test]
    fn a_wrong_hint_halts() {
        let mut state = 0x5_u64;
        let modulus = modulus_of(&mut state, 0, 64, true);
        let base = random_bytes(&mut state, 64);
        let corruptions: [syscall::Corruption; 4] = [
            |quotient, _, _| quotient[0] = quotient[0].wrapping_add(1),
            |_, remainder, _| remainder[0] = remainder[0].wrapping_add(1),
            |quotient, remainder, _| {
                // r + N with q - 1: Euclid's equation still holds, with r >= N.
                let modulus = MODULUS.with(|cell| cell.borrow().clone());
                let mut carry = 0u128;
                for (index, limb) in remainder.iter_mut().enumerate() {
                    let total = u128::from(*limb)
                        + u128::from(modulus.get(index).copied().unwrap_or(0))
                        + carry;
                    *limb = total as u64;
                    carry = total >> 64;
                }
                let mut borrow = true;
                for limb in quotient.iter_mut() {
                    if !borrow {
                        break;
                    }
                    let (value, under) = limb.overflowing_sub(1);
                    *limb = value;
                    borrow = under;
                }
            },
            |quotient, remainder, lengths| {
                lengths[0] = quotient.len() + 4;
                lengths[1] = remainder.len() + 4;
            },
        ];
        MODULUS.with(|cell| *cell.borrow_mut() = bigint::from_be_bytes(&modulus));
        for corruption in corruptions {
            let mut scratch = Scratch::boxed();
            with_corruption(corruption, || {
                ours(&base, &[0x01, 0x00, 0x01], &modulus, &mut scratch);
            });
        }
    }

    std::thread_local! {
        static MODULUS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The check itself, on a true division and on each wrong one.
    #[test]
    fn the_division_check_accepts_only_the_true_division() {
        let mut state = 0x6_u64;
        for n in [2usize, 3, 8, 32] {
            let module: Vec<Word> = (0..n)
                .map(|index| {
                    let mut word = [
                        next(&mut state),
                        next(&mut state),
                        next(&mut state),
                        next(&mut state),
                    ];
                    if index + 1 == n {
                        word[3] |= 1 << 62;
                    }
                    word
                })
                .collect();
            let t: Vec<Word> = (0..2 * n)
                .map(|_| {
                    [
                        next(&mut state),
                        next(&mut state),
                        next(&mut state),
                        next(&mut state),
                    ]
                })
                .collect();
            let (q, r) = bigint::div_rem(t.as_flattened(), module.as_flattened());
            let to_words = |limbs: &[u64], words: usize| -> Vec<Word> {
                let mut out = vec![ZERO; words];
                for (slot, limb) in out.as_flattened_mut().iter_mut().zip(limbs) {
                    *slot = *limb;
                }
                out
            };
            let quotient = to_words(&q, n + 1);
            let remainder = to_words(&r, n);
            let lengths = [4 * (n + 1), 4 * n];
            let mut check = [ZERO; 2 * MAX + 1];
            assert!(division_holds(
                &t, &module, &quotient, &remainder, lengths, &mut check
            ));
            let mut wrong_q = quotient.clone();
            wrong_q[0][0] ^= 1;
            assert!(!division_holds(
                &t, &module, &wrong_q, &remainder, lengths, &mut check
            ));
            let mut wrong_r = remainder.clone();
            wrong_r[0][0] ^= 1;
            assert!(!division_holds(
                &t, &module, &quotient, &wrong_r, lengths, &mut check
            ));
            assert!(!division_holds(
                &t, &module, &quotient, &module, lengths, &mut check
            ));
            for oversized in [[4 * (n + 1) + 1, 4 * n], [4 * (n + 1), 4 * n + 1]] {
                assert!(!division_holds(
                    &t, &module, &quotient, &remainder, oversized, &mut check
                ));
            }
        }
    }

    /// The scratch is a fixed 37,088 bytes, sized for EIP-7823's longest operands, whatever the
    /// calls: nothing in this module allocates per call.
    #[test]
    fn the_scratch_is_bounded() {
        assert_eq!(MAX * 32, crate::MODEXP_MAX_LEN);
        assert_eq!(core::mem::size_of::<Scratch>(), 37_088);
    }

    std::thread_local! {
        /// Montgomery products by how they ended: t reached R, t - N did not borrow, t kept;
        /// and the row-1 carries into t_(k+1).
        static REACHED: core::cell::Cell<[usize; 4]> = const { core::cell::Cell::new([0; 4]) };
    }

    pub(super) fn count(top: bool, no_borrow: bool) {
        REACHED.with(|reached| {
            let mut counts = reached.get();
            let slot = if top {
                0
            } else if no_borrow {
                1
            } else {
                2
            };
            counts[slot] += 1;
            reached.set(counts);
        });
    }

    pub(super) fn count_above(above: bool) {
        REACHED.with(|reached| {
            let mut counts = reached.get();
            counts[3] += usize::from(above);
            reached.set(counts);
        });
    }

    std::thread_local! {
        /// Whether `written_out` may pick the written-out product, and how many it ran.
        static WRITTEN_OUT: core::cell::Cell<(bool, usize)> = const { core::cell::Cell::new((true, 0)) };
    }

    pub(super) fn written_out_allowed() -> bool {
        WRITTEN_OUT.with(|state| state.get().0)
    }

    pub(super) fn count_written_out() {
        WRITTEN_OUT.with(|state| {
            let (allowed, count) = state.get();
            state.set((allowed, count + 1));
        });
    }

    fn written_out_runs(allowed: bool) -> usize {
        WRITTEN_OUT.with(|state| {
            let (_, count) = state.get();
            state.set((allowed, count));
            count
        })
    }

    fn products_made() -> usize {
        REACHED.with(|reached| reached.get()[..3].iter().sum())
    }

    fn routed(
        base: &[u8],
        exponent: &[u8],
        modulus: &[u8],
        scratch: &mut Scratch,
        montgomery_from_bits: usize,
    ) -> Vec<u8> {
        let mut out = vec![0u8; modulus.len()];
        assert!(modexp_routed(
            base,
            exponent,
            modulus,
            &mut out,
            scratch,
            montgomery_from_bits
        ));
        out
    }

    /// Odd moduli of 2 to 32 words, among them 49 bytes (a 17-byte top word), all ones
    /// (2^(256k) - 1, so t reaches R), a low word of 1 (-N^-1 = 2^256 - 1) and of 2^256 - 1.
    fn odd_moduli(state: &mut u64) -> Vec<Vec<u8>> {
        let mut moduli = Vec::new();
        for significant in [49, 63, 64, 65, 96, 128, 200, 257, 1024] {
            moduli.push(modulus_of(state, 0, significant, true));
        }
        for significant in [64, 128, 1024] {
            moduli.push(vec![0xff; significant]);
        }
        for significant in [64, 160] {
            let mut low_one = modulus_of(state, 0, significant, true);
            let length = low_one.len();
            low_one[length - 32..].fill(0);
            low_one[length - 1] = 1;
            moduli.push(low_one);
            let mut low_ones = modulus_of(state, 0, significant, true);
            low_ones[length - 32..].fill(0xff);
            moduli.push(low_ones);
        }
        moduli
    }

    /// Forced onto the Montgomery path (from 0 bits) and onto the plain one (never), every
    /// operand agrees with the other path and with the host arm, and the Montgomery products
    /// reach every ending: t at R, t - N kept, t kept, and a carry into t_(k+1).
    #[test]
    fn the_montgomery_path_matches_the_plain_path_and_the_host() {
        let mut scratch = Scratch::boxed();
        let mut state = 0x5_u64;
        let before = REACHED.with(|reached| reached.get());
        for modulus in odd_moduli(&mut state) {
            let value = bigint::from_be_bytes(&modulus);
            let be = |value: &[u64]| bigint::to_be_bytes(value, value.len() * 8);
            let mut below = value.clone();
            below[0] = below[0].wrapping_sub(1);
            let mut above = value.clone();
            above[0] = above[0].wrapping_add(1);
            let bases: Vec<Vec<u8>> = vec![
                vec![],
                vec![1],
                vec![2],
                modulus.clone(),
                be(&below),
                be(&above),
                be(&bigint::mul(&value, &[3])),
                random_bytes(&mut state, modulus.len()),
                random_bytes(&mut state, 1024),
            ];
            let short = modulus.len() <= 128;
            let mut exponents: Vec<Vec<u8>> = vec![vec![], vec![1], vec![2], vec![3]];
            for bits in [15, 16, 17, 256] {
                exponents.extend(exponents_of(&mut state, bits));
            }
            exponents.push(vec![0xff; if short { 1024 } else { 8 }]);
            for base in &bases {
                for exponent in &exponents {
                    let made = products_made();
                    let montgomery = routed(base, exponent, &modulus, &mut scratch, 0);
                    let plain = routed(base, exponent, &modulus, &mut scratch, usize::MAX);
                    let expected = bigint::modexp(base, exponent, &modulus);
                    let case = format!(
                        "base {} exponent {} modulus {}",
                        primitives::hex::encode(base),
                        primitives::hex::encode(exponent),
                        primitives::hex::encode(&modulus)
                    );
                    assert_eq!(montgomery, expected, "Montgomery: {case}");
                    assert_eq!(plain, expected, "plain: {case}");
                    // A zero exponent, or a base of 0 or 1 mod N, ends before any product.
                    let (_, reduced) = bigint::div_rem(&bigint::from_be_bytes(base), &value);
                    let small = reduced.iter().skip(1).all(|limb| *limb == 0)
                        && reduced.first().is_none_or(|limb| *limb <= 1);
                    if !exponent.is_empty() && !small {
                        assert!(products_made() > made, "the Montgomery path ran: {case}");
                    }
                }
            }
        }
        let after = REACHED.with(|reached| reached.get());
        for (index, ending) in ["t at R", "t - N", "t kept", "a carry into t_(k+1)"]
            .iter()
            .enumerate()
        {
            assert!(after[index] > before[index], "no product reached {ending}");
        }
    }

    /// Odd moduli of two words: 49 to 64 bytes, all ones (so t reaches R), and a low word of 1
    /// and of 2^256 - 1.
    fn two_word_moduli(state: &mut u64) -> Vec<Vec<u8>> {
        let mut moduli: Vec<Vec<u8>> = [49, 50, 56, 63, 64]
            .iter()
            .map(|&significant| modulus_of(state, 0, significant, true))
            .collect();
        moduli.push(vec![0xff; 64]);
        moduli.push([vec![0; 5], vec![0xff; 59]].concat());
        for low in [0x00, 0xff] {
            let mut modulus = modulus_of(state, 0, 64, true);
            modulus[32..].fill(low);
            modulus[63] |= 1;
            moduli.push(modulus);
        }
        moduli
    }

    /// At k = 2, the written-out product (on) and the general one (off) give the same result as
    /// each other and the host arm on every operand, squares and products alike, and the
    /// written-out products reach every ending: t at R, t - N, t kept, a carry into t_2.
    #[test]
    fn the_written_out_product_matches_the_general_one() {
        let mut scratch = Scratch::boxed();
        let mut state = 0x7_u64;
        let mut written = REACHED.with(|reached| reached.get());
        let mut reached_written = [0usize; 4];
        for modulus in two_word_moduli(&mut state) {
            let value = bigint::from_be_bytes(&modulus);
            let be = |value: &[u64]| bigint::to_be_bytes(value, value.len() * 8);
            let mut below = value.clone();
            below[0] = below[0].wrapping_sub(1);
            let bases: Vec<Vec<u8>> = vec![
                vec![2],
                vec![3],
                be(&below),
                be(&bigint::mul(&value, &[5])),
                random_bytes(&mut state, modulus.len()),
                random_bytes(&mut state, 1024),
                vec![0xff; 64],
            ];
            let mut exponents: Vec<Vec<u8>> = vec![vec![1], vec![2], vec![3]];
            for bits in [15, 16, 17, 84, 85, 256, 1024] {
                exponents.extend(exponents_of(&mut state, bits));
            }
            exponents.push(vec![0xff; 1024]);
            for base in &bases {
                for exponent in &exponents {
                    let expected = bigint::modexp(base, exponent, &modulus);
                    let case = format!(
                        "base {} exponent {} modulus {}",
                        primitives::hex::encode(base),
                        primitives::hex::encode(exponent),
                        primitives::hex::encode(&modulus)
                    );
                    let before = written_out_runs(true);
                    let on = routed(base, exponent, &modulus, &mut scratch, 0);
                    let after = written_out_runs(false);
                    let now = REACHED.with(|reached| reached.get());
                    for (total, (later, earlier)) in
                        reached_written.iter_mut().zip(now.iter().zip(&written))
                    {
                        *total += later - earlier;
                    }
                    let off = routed(base, exponent, &modulus, &mut scratch, 0);
                    assert_eq!(written_out_runs(true), after, "off ran none: {case}");
                    written = REACHED.with(|reached| reached.get());
                    assert_eq!(on, expected, "written out: {case}");
                    assert_eq!(off, expected, "general: {case}");
                    // A base of 0 or 1 mod N ends before any product.
                    let (_, reduced) = bigint::div_rem(&bigint::from_be_bytes(base), &value);
                    let small = reduced.iter().skip(1).all(|limb| *limb == 0)
                        && reduced.first().is_none_or(|limb| *limb <= 1);
                    if !small {
                        assert!(after > before, "the written-out product ran: {case}");
                    }
                }
            }
        }
        for (count, ending) in
            reached_written
                .iter()
                .zip(["t at R", "t - N", "t kept", "a carry into t_2"])
        {
            assert!(*count > 0, "no written-out product reached {ending}");
        }
    }

    #[test]
    fn the_negated_inverse_is_minus_the_inverse_mod_2_256() {
        let mut state = 0x6_u64;
        let mut lows: Vec<Word> = vec![ONE, [3, 0, 0, 0], [u64::MAX; 4], [u64::MAX, 0, 0, 1 << 63]];
        for _ in 0..200 {
            lows.push([
                next(&mut state) | 1,
                next(&mut state),
                next(&mut state),
                next(&mut state),
            ]);
        }
        for low in lows {
            let inverse = negated_inverse(&low);
            let (mut product, mut high) = (ZERO, ZERO);
            arith256(&low, &inverse, &ZERO, &mut product, &mut high);
            assert_eq!(product, [u64::MAX; 4], "n0 {low:x?}");
        }
    }
}
