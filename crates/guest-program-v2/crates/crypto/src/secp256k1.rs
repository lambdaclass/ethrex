//! ECDSA public-key recovery on secp256k1 (transaction senders and the ECRECOVER precompile) over
//! ziskos's curve syscalls, as `Q = u1·G + u2·R` with `u1 = -z/r` and `u2 = s/r` modulo n. Any
//! schedule of exact additions and doublings that sums the same multiples gives the same point:
//! - the G part adds entries of two static tables, `[d]G` and `[d](2^128 G)` (`build.rs`), at
//!   the signed radix-2^12 digits of u1's two 128-bit halves, 22 additions and no doublings of
//!   its own;
//! - the R part splits `u2 ≡ k1 + k2·λ` (GLV, both halves below 2^128) and adds the width-5 NAF
//!   digits of each half over `R, 3R, ..., 15R` and their images `φ(P) = (β·x, y) = [λ]P`.
//!
//! Both run in one loop of 127 doublings and 70 additions (measured), where zisklib's 4-way
//! Straus loop makes about 126 and 130 for the same point.
//!
//! The curve syscalls take neither the point at infinity nor two points with the same x, so every
//! addition in the loop goes through [`add`], which doubles or yields infinity instead.
//!
//! R's y and `r^-1` come from ziskos's helpers `lift_x_secp256k1_c` and `inv_fn_secp256k1_c`:
//! each checks its fcall's answer (`y^2 = x^3 + 7` with the asked parity; `r·r^-1 ≡ 1`) and
//! halts on a wrong one, so a dishonest prover gets no output rather than a wrong key. The GLV
//! split is ziskos's hint (`fcall_secp256k1_glv_decompose`), checked here before use ([`split`]):
//! both magnitudes below 2^128, the signs bits, and `±k1 ± k2·λ ≡ u2 (mod n)`; a hint that fails
//! halts. Any split that passes gives the same point, [k1]R and [k2]φ(R) summing to [u2]R, and
//! the hint's producer always finds one: its Babai rounding over the basis
//! `(a1, b1), (a2, b2)` bounds `|k1| ≤ (|a1| + |a2|)/2` and `|k2| ≤ (|b1| + |b2|)/2`, both below
//! 2^128 (the tests check the integers).
//!
//! Compiled on the host under `cfg(test)` against models of the syscalls.

use core::mem::MaybeUninit;

use crate::modexp384::mul_add_mod;

type Limbs = [u64; 4];

/// ziskos's `SyscallPoint256`: an affine point, little-endian limbs.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    x: Limbs,
    y: Limbs,
}

include!(concat!(env!("OUT_DIR"), "/secp256k1_tables.rs"));

const ZERO: Limbs = [0; 4];
/// The base field's modulus.
const P: Limbs = [
    0xFFFF_FFFE_FFFF_FC2F,
    0xFFFF_FFFF_FFFF_FFFF,
    0xFFFF_FFFF_FFFF_FFFF,
    0xFFFF_FFFF_FFFF_FFFF,
];
/// The group order.
const N: Limbs = [
    0xBFD2_5E8C_D036_4141,
    0xBAAE_DCE6_AF48_A03B,
    0xFFFF_FFFF_FFFF_FFFE,
    0xFFFF_FFFF_FFFF_FFFF,
];
/// A cube root of unity in the base field: `φ(x, y) = (β·x, y) = [λ](x, y)`.
const BETA: Limbs = [
    0xC139_6C28_7195_01EE,
    0x9CF0_4975_12F5_8995,
    0x6E64_479E_AC34_34E9,
    0x7AE9_6A2B_657C_0710,
];
/// λ, the scalar the endomorphism φ multiplies by: `φ(P) = [λ]P` on the curve.
const LAMBDA: Limbs = [
    0xDF02_967C_1B23_BD72,
    0x122E_22EA_2081_6678,
    0xA526_1C02_8812_645A,
    0x5363_AD4C_C05C_30E0,
];

/// Signed digits of a 128-bit half in radix `2^RADIX_BITS`, one more than its chunks for the
/// carry out of the top one.
const RADIX_DIGITS: usize = 128 / RADIX_BITS as usize + 1;
/// Width-5 NAF positions of a value below 2^128: 0 to 128.
const NAF_POSITIONS: usize = 129;

/// What [`recover`] found.
pub(crate) enum Recovery {
    /// The public key, `x ‖ y` big-endian.
    Key([u8; 64]),
    /// No key: `r` or `s` outside `[1, n)`, a recovery id above 1, an `r` that is no curve
    /// x-coordinate, or the point at infinity.
    Rejected,
}

/// The key that signed the hash `msg` with `sig = r ‖ s` and y parity `recovery_id`.
pub(crate) fn recover(msg: &[u8; 32], sig: &[u8; 64], recovery_id: u8) -> Recovery {
    let (Some(r_bytes), Some(s_bytes)) = (sig.first_chunk::<32>(), sig.last_chunk::<32>()) else {
        return Recovery::Rejected;
    };
    let (r, s, z) = (limbs(r_bytes), limbs(s_bytes), limbs(msg));
    if recovery_id > 1 || !is_scalar(&r) || !is_scalar(&s) {
        return Recovery::Rejected;
    }
    let mut point_r = Point { x: ZERO, y: ZERO };
    // SAFETY: 32 readable bytes and 8 writable, aligned limbs.
    if unsafe {
        syscall::lift_x_secp256k1_c(
            r_bytes.as_ptr(),
            recovery_id,
            (&raw mut point_r).cast::<u64>(),
        )
    } == 0
    {
        return Recovery::Rejected;
    }
    let mut r_inverse = ZERO;
    // SAFETY: r is not zero modulo n, and both operands are 4 aligned limbs.
    unsafe { syscall::inv_fn_secp256k1_c(r.as_ptr(), r_inverse.as_mut_ptr()) };
    let u1 = negate(&mul_add_mod(&z, &r_inverse, &ZERO, &N), &N);
    let u2 = mul_add_mod(&s, &r_inverse, &ZERO, &N);
    match double_mul(&u1, &split(&u2), &point_r) {
        Some(key) => Recovery::Key(encode(&key)),
        None => Recovery::Rejected,
    }
}

/// `u2` as `(-1)^negate1 · k1 + (-1)^negate2 · k2 · λ (mod n)`.
struct Split {
    k1: u128,
    negate1: bool,
    k2: u128,
    negate2: bool,
}

/// The GLV split of `k < n` from ziskos's hint, checked before use: both magnitudes below 2^128,
/// both signs bits, and `(-1)^negate1·k1 + (-1)^negate2·k2·λ ≡ k (mod n)`. A hint that fails
/// halts before any output.
fn split(k: &Limbs) -> Split {
    let mut hint = [0u64; 10];
    // SAFETY: 4 readable limbs and 10 writable ones.
    unsafe { syscall::guest_zisk_secp256k1_glv_hint(k.as_ptr(), hint.as_mut_ptr()) };
    checked_split(k, &hint)
}

/// [`split`]'s check of the hint `k1 ‖ k2 ‖ sign1 ‖ sign2`, little-endian limbs.
///
/// Out of line: it runs once per recovery, and inlined into it, it can change how LLVM loads
/// [`double_mul`]'s digits (with byte-sized digits, as sign-extending `lb`s, about 14 K of cost
/// per recovery).
#[inline(never)]
fn checked_split(k: &Limbs, hint: &[u64; 10]) -> Split {
    let [
        k1_low,
        k1_high,
        k1_2,
        k1_3,
        k2_low,
        k2_high,
        k2_2,
        k2_3,
        sign1,
        sign2,
    ] = *hint;
    if (k1_2 | k1_3 | k2_2 | k2_3) != 0 || sign1 > 1 || sign2 > 1 {
        halt();
    }
    let signed = |low: u64, high: u64, negative: u64| {
        let magnitude = [low, high, 0, 0];
        if negative == 1 {
            negate(&magnitude, &N)
        } else {
            magnitude
        }
    };
    let k1 = signed(k1_low, k1_high, sign1);
    let k2 = signed(k2_low, k2_high, sign2);
    if mul_add_mod(&k2, &LAMBDA, &k1, &N) != *k {
        halt();
    }
    Split {
        k1: u128::from(k1_low) | (u128::from(k1_high) << 64),
        negate1: sign1 == 1,
        k2: u128::from(k2_low) | (u128::from(k2_high) << 64),
        negate2: sign2 == 1,
    }
}

/// The deliberate halt of a failed hint check, before any output; no honest prover reaches it.
#[cold]
fn halt() -> ! {
    panic!("secp256k1's GLV hint failed its check");
}

/// `u1·G + u2·R` for the split of `u2`, or `None` for the point at infinity.
///
/// Every position from the top adds, in order, k1's and k2's R-table entries and at u1's radix
/// positions its two G digits, after doubling the sum. The positions are written out, one block
/// each: from 128 to 120 with the point-at-infinity flag, and below, once the sum is finite, a
/// doubling, one load of both entries and a branch when neither is due. A sum still at infinity
/// at 120, or brought to it by an addition below, goes on through [`Ladder`], which visits only
/// the positions with something to add. Every path makes the same curve syscalls in the same
/// order.
fn double_mul(u1: &Limbs, split: &Split, r: &Point) -> Option<Point> {
    // The sum first, so that it sits low in the frame: past the R tables, more than 2,047 bytes
    // up, its address would take two adds before every curve syscall instead of one.
    let mut sum_slot = *r;
    let sum = &mut sum_slot;
    let g_low = radix_digits(u128::from(u1[0]) | (u128::from(u1[1]) << 64));
    let g_high = radix_digits(u128::from(u1[2]) | (u128::from(u1[3]) << 64));
    let mut schedule = Schedule {
        entries: [0; NAF_POSITIONS],
        occupied: G_POSITIONS,
    };
    schedule.naf(split.k1, 0, usize::from(split.negate1));
    schedule.naf(split.k2, 1, usize::from(split.negate2));
    let tables = naf_tables(r);
    // Locals, not fields: the curve syscalls write memory, so anything read through a pointer
    // would be read again after each one.
    let entries = &schedule.entries;
    // The G tables' addresses, taken once: written at each radix position, each was a
    // pc-relative pair whose second instruction is free only when the linker happens to leave
    // the table's offset from it a multiple of 4,096, so any change to the code's size moved the
    // cost of a recovery, as it does for any constant addressed pc-relative.
    let (g_table, g128_table): (SignedTable<'_>, SignedTable<'_>) =
        core::hint::black_box(((&G_TABLE, &G_TABLE_NEG), (&G128_TABLE, &G128_TABLE_NEG)));
    let mut at_infinity = true;
    let ladder = |sum: Point, at_infinity: bool, position: usize| Ladder {
        sum,
        at_infinity,
        position,
        schedule: &schedule,
        tables: &tables,
        g_low: &g_low,
        g_high: &g_high,
    };

    macro_rules! top {
        ($($position:literal)*) => {$(
            if !at_infinity {
                // SAFETY: a finite point.
                unsafe { syscall::syscall_secp256k1_dbl(&mut *sum) };
            }
            let pair = entries[$position];
            if pair != 0 {
                let (first, second) = (pair & 0xffff, pair >> 16);
                if first != 0 {
                    add(sum, &mut at_infinity, table_entry(&tables, first));
                }
                if second != 0 {
                    add(sum, &mut at_infinity, table_entry(&tables, second));
                }
            }
            if $position % RADIX_BITS as usize == 0 {
                let j = $position / RADIX_BITS as usize;
                add_table(sum, &mut at_infinity, g_table, g_low[j]);
                add_table(sum, &mut at_infinity, g128_table, g_high[j]);
            }
        )*};
    }
    macro_rules! chain {
        ($($position:literal)*) => {$(
            // SAFETY: a finite point, as the chain's sum always is.
            unsafe { syscall::syscall_secp256k1_dbl(&mut *sum) };
            let pair = entries[$position];
            if pair != 0 {
                let (first, second) = (pair & 0xffff, pair >> 16);
                if first != 0 && !add_finite(sum, table_entry(&tables, first)) {
                    return ladder(*sum, true, $position).resume($position, 1);
                }
                if second != 0 && !add_finite(sum, table_entry(&tables, second)) {
                    return ladder(*sum, true, $position).resume($position, 2);
                }
            }
            if $position % RADIX_BITS as usize == 0 {
                let j = $position / RADIX_BITS as usize;
                if !add_digit_finite(sum, g_table, g_low[j]) {
                    return ladder(*sum, true, $position).resume($position, 3);
                }
                if !add_digit_finite(sum, g128_table, g_high[j]) {
                    return ladder(*sum, true, $position).resume($position, 4);
                }
            }
        )*};
    }
    const { assert!(NAF_POSITIONS == 129 && (RADIX_DIGITS - 1) * RADIX_BITS as usize == 120) };
    top!(128 127 126 125 124 123 122 121 120);
    if at_infinity {
        let mut rest = ladder(*sum, true, 120);
        rest.visit(below(schedule.occupied, 120), 0);
        return rest.result();
    }
    chain!(119 118 117 116 115 114 113 112 111 110 109 108 107 106 105 104 103 102 101 100 99 98 97 96 95 94 93 92 91 90 89 88 87 86 85 84 83 82 81 80 79 78 77 76 75 74 73 72 71 70 69 68 67 66 65 64 63 62 61 60 59 58 57 56 55 54 53 52 51 50 49 48 47 46 45 44 43 42 41 40 39 38 37 36 35 34 33 32 31 30 29 28 27 26 25 24 23 22 21 20 19 18 17 16 15 14 13 12 11 10 9 8 7 6 5 4 3 2 1 0);
    Some(*sum)
}

/// The bits of `words` below `position`.
fn below(words: [u64; 3], position: usize) -> [u64; 3] {
    let mut kept = words;
    for (index, word) in kept.iter_mut().enumerate() {
        let base = index * 64;
        if position <= base {
            *word = 0;
        } else if position < base + 64 {
            *word &= (1 << (position - base)) - 1;
        }
    }
    kept
}

/// [`double_mul`]'s state off its written-out blocks: the sum, whether it is the point at
/// infinity, and the last position visited, from which the next one doubles down.
struct Ladder<'a> {
    sum: Point,
    at_infinity: bool,
    position: usize,
    schedule: &'a Schedule,
    tables: &'a [Point; 32],
    g_low: &'a [i64; RADIX_DIGITS],
    g_high: &'a [i64; RADIX_DIGITS],
}

impl Ladder<'_> {
    fn result(&self) -> Option<Point> {
        (!self.at_infinity).then_some(self.sum)
    }

    /// The additions due at `position` from `stage` on, the sum possibly at infinity: k1's entry
    /// (stage 0), k2's (1), and at a radix position u1's low (2) and high (3) G digits.
    fn add_from(&mut self, position: usize, stage: u8) {
        let pair = self.schedule.entries.get(position).copied().unwrap_or(0);
        let (first, second) = (pair & 0xffff, pair >> 16);
        if stage == 0 && first != 0 {
            let entry = table_entry(self.tables, first);
            add(&mut self.sum, &mut self.at_infinity, entry);
        }
        if stage <= 1 && second != 0 {
            let entry = table_entry(self.tables, second);
            add(&mut self.sum, &mut self.at_infinity, entry);
        }
        if position.is_multiple_of(RADIX_BITS as usize) {
            let j = position / RADIX_BITS as usize;
            if let (true, Some(low)) = (stage <= 2, self.g_low.get(j)) {
                add_table(
                    &mut self.sum,
                    &mut self.at_infinity,
                    (&G_TABLE, &G_TABLE_NEG),
                    *low,
                );
            }
            if let (true, Some(high)) = (stage <= 3, self.g_high.get(j)) {
                let tables = (&G128_TABLE[..], &G128_TABLE_NEG[..]);
                add_table(&mut self.sum, &mut self.at_infinity, tables, *high);
            }
        }
    }

    /// Visits the positions of `words`, the top first, each below the last one visited: doubles
    /// down to each and adds what is due there, then doubles down to `stop`.
    fn visit(&mut self, words: [u64; 3], stop: usize) {
        let mut word_index = words.len();
        let mut word = 0u64;
        loop {
            while word == 0 {
                if word_index == 0 {
                    if !self.at_infinity {
                        double_times(&mut self.sum, self.position - stop);
                    }
                    self.position = stop;
                    return;
                }
                word_index -= 1;
                word = words.get(word_index).copied().unwrap_or(0);
            }
            let bit = 63 - word.leading_zeros() as usize;
            word ^= 1 << bit;
            let next = word_index * 64 + bit;
            if !self.at_infinity {
                double_run(&mut self.sum, self.position - next);
            }
            self.position = next;
            self.add_from(next, 0);
        }
    }

    /// The written-out blocks' sum reached infinity at `position`, before the addition `stage`
    /// (as in [`Ladder::add_from`]): the rest of that position's additions and the positions
    /// below it, visited with the flag.
    #[cold]
    #[inline(never)]
    fn resume(mut self, position: usize, stage: u8) -> Option<Point> {
        self.add_from(position, stage);
        self.visit(below(self.schedule.occupied, position), 0);
        self.result()
    }
}

/// `sum += p` for a finite `sum` and `p`; false when the sum is the point at infinity, which the
/// syscalls cannot take.
#[inline(always)]
fn add_finite(sum: &mut Point, p: &Point) -> bool {
    if sum.x[0] != p.x[0] || sum.x != p.x {
        // SAFETY: two finite points with different x.
        unsafe { syscall::syscall_secp256k1_add(sum, p) };
        true
    } else if sum.y == p.y {
        // SAFETY: a finite point with y != 0.
        unsafe { syscall::syscall_secp256k1_dbl(sum) };
        true
    } else {
        false
    }
}

/// A static table `[d]T` and its negation `-[d]T`, for `d` from 0 to `2^(RADIX_BITS - 1)`.
type SignedTable<'t> = (&'t [Point], &'t [Point]);

/// [`add_finite`] of `[digit]·T` for the tables `[d]T` and `-[d]T`; true for a zero digit. A
/// negative digit reads the negated table, so no negated point is built.
#[inline(always)]
fn add_digit_finite(sum: &mut Point, (table, negated): SignedTable<'_>, digit: i64) -> bool {
    let entries = if digit < 0 { negated } else { table };
    match entries.get(digit.unsigned_abs() as usize) {
        Some(entry) if digit != 0 => add_finite(sum, entry),
        _ => true,
    }
}

/// `point` doubled `times` times; finite throughout, since n is odd and no finite point has
/// y = 0.
#[inline(always)]
fn double_times(point: &mut Point, times: usize) {
    for _ in 0..times {
        // SAFETY: a finite point; none has y = 0, since n is odd.
        unsafe { syscall::syscall_secp256k1_dbl(point) };
    }
}

/// [`double_times`] for `times` at least 1, the gap between two visited positions, with the
/// count tested after each doubling only.
#[inline(always)]
fn double_run(point: &mut Point, times: usize) {
    let mut left = times;
    loop {
        // SAFETY: as in `double_times`.
        unsafe { syscall::syscall_secp256k1_dbl(point) };
        left = left.wrapping_sub(1);
        if left == 0 {
            break;
        }
    }
}

/// What [`double_mul`]'s ladder adds where: at each position 0 to 128, k1's (low 16 bits) and
/// k2's (the 16 above) R-table entries ([`NAF_ENTRIES`], 0 for none), so that both are one load;
/// and a bit for each position that has an entry or is one of u1's radix positions, 64 to a
/// word.
struct Schedule {
    entries: [u64; NAF_POSITIONS],
    occupied: [u64; 3],
}

/// The bits of u1's radix positions, `j·RADIX_BITS` for each of its digits.
const G_POSITIONS: [u64; 3] = {
    let mut words = [0u64; 3];
    let mut j = 0;
    while j < RADIX_DIGITS {
        let position = j * RADIX_BITS as usize;
        words[position / 64] |= 1 << (position % 64);
        j += 1;
    }
    words
};

/// [`Schedule`]'s entry for a width-5 NAF digit, by `2·slot + sign` and the digit's low five bits
/// (a digit `d` from -15 to 15 has `d mod 32`), over 32: its point in [`naf_tables`]' 32, `[d]·P`
/// from the half's table or `[-d]·P` from the negated one, at index `i`, as `2i + 1`. Shifted
/// left 5 ([`Schedule::naf`]), that is the point's byte offset (a point is 64 bytes) with bit 5
/// set so that no entry is 0, which the ladder adds to the tables' address with one mask and no
/// shift ([`table_entry`]). Bytes, so the table is indexed without scaling.
const NAF_ENTRIES: [[u8; 32]; 4] = {
    let mut entries = [[0u8; 32]; 4];
    let mut key = 0;
    while key < 4 {
        let (slot, sign) = (key >> 1, key & 1);
        let mut window = 1;
        while window < 32 {
            let (negative, magnitude) = if window < 16 {
                (0, window)
            } else {
                (1, 32 - window)
            };
            let table = 2 * slot + (negative ^ sign);
            entries[key][window] = (2 * (table * 8 + magnitude / 2) + 1) as u8;
            window += 2;
        }
        key += 1;
    }
    entries
};

impl Schedule {
    /// Width-5 NAF digits of the half `k` in slot `slot`, each as the entry of `tables[2·slot]`
    /// (or the negated table, by the digit's sign xor `sign`, 1 when the half is negated).
    #[inline(always)]
    fn naf(&mut self, k: u128, slot: usize, sign: usize) {
        let entries = &NAF_ENTRIES[(2 * slot + sign) & 3];
        let shift = 16 * (slot & 1) + 5;
        let occupied = naf_with(k, &mut |position, digit| {
            if let Some(pair) = self.entries.get_mut(position) {
                *pair |= u64::from(entries[usize::from(digit as u8) & 31]) << shift;
            }
        });
        for (word, bits) in self.occupied.iter_mut().zip(occupied) {
            *word |= bits;
        }
    }
}

/// The point a [`Schedule`] entry names: its byte offset into `tables`, bit 5 masked off, which
/// LLVM folds with the index's scaling into one mask.
#[inline(always)]
fn table_entry(tables: &[Point; 32], entry: u64) -> &Point {
    &tables[(entry as usize >> 6) & 31]
}

/// `[(2i + 1)R, -(2i + 1)R, φ((2i + 1)R), -φ((2i + 1)R)]` for `i` in `0..8`, as `[8·table + i]`.
fn naf_tables(r: &Point) -> [Point; 32] {
    // Left uninitialized: every entry is written below, and zeroing the 2 KB first is a DMA
    // memset a recovery.
    let mut tables = [[MaybeUninit::<Point>::uninit(); 8]; 4];
    let mut multiple = *r;
    let mut twice = *r;
    // SAFETY: R is finite.
    unsafe { syscall::syscall_secp256k1_dbl(&mut twice) };
    // R, 3R, ..., 15R, each from the one before. Two of them never share an x: (2i + 1)R = ±2R
    // would make R's order, n, divide a number from 1 to 15.
    for i in 0..8 {
        if i > 0 {
            // SAFETY: two finite points with different x.
            unsafe { syscall::syscall_secp256k1_add(&mut multiple, &twice) };
        }
        let minus_y = negate_y(&multiple.y);
        let beta_x = mul_add_mod(&BETA, &multiple.x, &ZERO, &P);
        let [plus, minus, phi_plus, phi_minus] = &mut tables;
        plus[i].write(multiple);
        minus[i].write(Point {
            x: multiple.x,
            y: minus_y,
        });
        phi_plus[i].write(Point {
            x: beta_x,
            y: multiple.y,
        });
        phi_minus[i].write(Point {
            x: beta_x,
            y: minus_y,
        });
    }
    // SAFETY: every entry was written, and `MaybeUninit<Point>` has `Point`'s layout.
    unsafe { core::mem::transmute::<[[MaybeUninit<Point>; 8]; 4], [Point; 32]>(tables) }
}

/// `sum += p` for any finite `p`, the sum being the point at infinity when `at_infinity`: the
/// syscall needs two points with different x.
#[inline(always)]
fn add(sum: &mut Point, at_infinity: &mut bool, p: &Point) {
    if *at_infinity {
        *sum = *p;
        *at_infinity = false;
    } else if sum.x[0] != p.x[0] || sum.x != p.x {
        // SAFETY: two finite points with different x.
        unsafe { syscall::syscall_secp256k1_add(sum, p) };
    } else if sum.y == p.y {
        // SAFETY: a finite point with y != 0.
        unsafe { syscall::syscall_secp256k1_dbl(sum) };
    } else {
        *at_infinity = true;
    }
}

/// `sum += [digit]·T` for the tables `[d]T` and `-[d]T`, d in `0..=2^(RADIX_BITS - 1)`.
#[inline(always)]
fn add_table(
    sum: &mut Point,
    at_infinity: &mut bool,
    (table, negated): SignedTable<'_>,
    digit: i64,
) {
    let entries = if digit < 0 { negated } else { table };
    if let Some(entry) = entries.get(digit.unsigned_abs() as usize)
        && digit != 0
    {
        add(sum, at_infinity, entry);
    }
}

/// Width-5 NAF of `k`, each digit given to `set` with its position: odd digits from -15 to 15
/// summing to `k`, positions 0 to 128 in increasing order. Each 64-bit limb is recoded on its own,
/// by libsecp256k1's `ecmult_wnaf`, from the low limb, whose final carry (a 1 at 2^64) moves into
/// the high limb. Four zeros after a digit hold within a limb, not across the two, which costs
/// an addition at most and keeps every step on 64-bit words.
/// Returns a bit for each position with a digit, 64 to a word.
fn naf_with(k: u128, set: &mut impl FnMut(usize, i8)) -> [u64; 3] {
    let (carry, low) = naf_limb(k as u64, 0, set);
    // A carry out of the high limb, or into one that was all ones, is a 1 at 2^128.
    let (top_carry, high) = match ((k >> 64) as u64).checked_add(carry) {
        Some(high) => naf_limb(high, 64, set),
        None => (1, 0),
    };
    if top_carry == 1 {
        set(128, 1);
    }
    [low, high, top_carry]
}

/// [`naf_with`] into `digits[position][slot]`; returns the top nonzero position.
#[cfg(test)]
fn naf(k: u128, digits: &mut [[i8; 2]; NAF_POSITIONS], slot: usize) -> usize {
    let mut top = 0;
    naf_with(k, &mut |position, digit| {
        if let Some(pair) = digits.get_mut(position) {
            pair[slot & 1] = digit;
            top = position;
        }
    });
    top
}

/// The digits of `limb` at positions `base` and up, below `base + 64`; returns the carry into the
/// next limb, so that `limb = Σ digits + carry · 2^64`, and a bit for each digit's position less
/// `base`. The rest is shifted down as digits are taken, and a negative digit `w - 32` leaves
/// `(rest >> 5) + 1`, at most `2^(64 - position)`, so a carry is a single 1 landing exactly at
/// 2^64.
fn naf_limb(limb: u64, base: usize, set: &mut impl FnMut(usize, i8)) -> (u64, u64) {
    let mut rest = limb;
    let mut position = 0usize;
    let mut bits = 0u64;
    while rest != 0 {
        let zeros = rest.trailing_zeros();
        rest >>= zeros;
        position += zeros as usize;
        if position >= 64 {
            return (1, bits);
        }
        let window = (rest & 31) as i8;
        let digit = if window >= 16 {
            rest = (rest >> 5) + 1;
            window - 32
        } else {
            rest >>= 5;
            window
        };
        set(base + position, digit);
        bits |= 1 << position;
        position += 5;
    }
    (0, bits)
}

/// Signed radix-2^RADIX_BITS digits of `c`, least significant first, each in
/// `(-2^(RADIX_BITS - 1), 2^(RADIX_BITS - 1)]`. The top chunk has fewer than `RADIX_BITS - 1`
/// bits, so with a carry it stays within the half and no carry leaves it.
fn radix_digits(c: u128) -> [i64; RADIX_DIGITS] {
    let width = RADIX_BITS;
    let mask = (1u128 << width) - 1;
    let half = 1i64 << (width - 1);
    let mut digits = [0i64; RADIX_DIGITS];
    let mut carry = 0i64;
    for (j, digit) in digits.iter_mut().enumerate() {
        let chunk = (c.checked_shr(width * j as u32).unwrap_or(0) & mask) as i64 + carry;
        carry = i64::from(chunk > half);
        *digit = chunk - (carry << width);
    }
    digits
}

/// Whether `x` is in `[1, n)`.
fn is_scalar(x: &Limbs) -> bool {
    *x != ZERO && less(x, &N)
}

/// `a < b`.
fn less(a: &Limbs, b: &Limbs) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

/// `p - y` for a coordinate `y` in `[1, p)`, a finite point's, whose y is never 0 since n is
/// odd: p's three high limbs are all ones, so they subtract as complements.
#[inline(always)]
fn negate_y(y: &Limbs) -> Limbs {
    let (low, borrow) = P[0].overflowing_sub(y[0]);
    let (second, borrow) = (!y[1]).overflowing_sub(u64::from(borrow));
    let (third, borrow) = (!y[2]).overflowing_sub(u64::from(borrow));
    [low, second, third, (!y[3]).wrapping_sub(u64::from(borrow))]
}

/// `-x mod m` for `x < m`.
fn negate(x: &Limbs, m: &Limbs) -> Limbs {
    if *x == ZERO {
        return ZERO;
    }
    let mut difference = ZERO;
    let mut borrow = false;
    for i in 0..4 {
        let (step, first) = m[i].overflowing_sub(x[i]);
        let (step, second) = step.overflowing_sub(u64::from(borrow));
        difference[i] = step;
        borrow = first || second;
    }
    difference
}

/// 32 big-endian bytes as little-endian limbs.
fn limbs(bytes: &[u8; 32]) -> Limbs {
    let mut limbs = ZERO;
    for (limb, chunk) in limbs.iter_mut().zip(bytes.as_chunks::<8>().0.iter().rev()) {
        *limb = u64::from_be_bytes(*chunk);
    }
    limbs
}

/// `x ‖ y` big-endian.
fn encode(point: &Point) -> [u8; 64] {
    let mut out = [0u8; 64];
    let (x_out, y_out) = out.split_at_mut(32);
    for (coordinate, out) in [(&point.x, x_out), (&point.y, y_out)] {
        for (chunk, limb) in out.chunks_exact_mut(8).zip(coordinate.iter().rev()) {
            chunk.copy_from_slice(&limb.to_be_bytes());
        }
    }
    out
}

/// The long MODEXP path's products share this declaration: a second one with its own
/// parameter type would clash with it.
pub(crate) use syscall::syscall_arith256;

/// ziskos's `SyscallArith256Params`: `dh ‖ dl = a·b + c`.
#[repr(C)]
pub(crate) struct Arith256 {
    pub(crate) a: *const Limbs,
    pub(crate) b: *const Limbs,
    pub(crate) c: *const Limbs,
    pub(crate) dl: *mut Limbs,
    pub(crate) dh: *mut Limbs,
}

/// ziskos's C symbols, linked by `bin/zisk`, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        /// The sum is written to `p1`.
        pub fn syscall_secp256k1_add(p1: *mut super::Point, p2: *const super::Point);
        pub fn syscall_secp256k1_dbl(point: *mut super::Point);
        pub fn syscall_arith256(params: *mut super::Arith256);
        /// 1 and `x ‖ y` (8 little-endian limbs) for the point with x-coordinate `x` (32 bytes,
        /// big-endian) and the asked parity of y; 0 when `x^3 + 7` is not a square.
        pub fn lift_x_secp256k1_c(x: *const u8, y_is_odd: u8, point: *mut u64) -> u8;
        /// `x^-1 mod n` for `x` not zero modulo n.
        pub fn inv_fn_secp256k1_c(x: *const u64, inverse: *mut u64);
        /// ziskos's `fcall_secp256k1_glv_decompose` of the 4 limbs at `k` into 10 at `out`:
        /// `k1 ‖ k2 ‖ sign1 ‖ sign2`, unchecked.
        pub fn guest_zisk_secp256k1_glv_hint(k: *const u64, out: *mut u64);
    }
}

/// What the syscalls compute, so the ZisK arm runs on the host in tests. The curve models
/// assert the syscalls' preconditions, so a test fails where ziskemu would compute garbage.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use core::cell::{Cell, RefCell};
    use core::cmp::Ordering;

    use super::{Arith256, Limbs, N, P, Point};
    use crate::host::bigint;

    /// Each curve syscall's first operand, and the second for an addition.
    pub(super) type Trace = Vec<(Point, Option<Point>)>;

    thread_local! {
        /// The curve syscalls in order, while it holds a list.
        pub(super) static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
    }

    fn trace(operand: Point, addend: Option<Point>) {
        TRACE.with(|trace| {
            if let Some(list) = trace.borrow_mut().as_mut() {
                list.push((operand, addend));
            }
        });
    }

    /// How the GLV hint lies: a magnitude at 2^128, a sign of 2, a wrong k2 below 2^128, or
    /// k1's sign flipped.
    #[derive(Clone, Copy, Debug)]
    pub(super) enum Lie {
        Magnitude1,
        Magnitude2,
        Sign1,
        Sign2,
        WrongK2,
        FlippedSign1,
    }

    thread_local! {
        pub(super) static LIE: Cell<Option<Lie>> = const { Cell::new(None) };
    }

    /// The producer's basis (ziskos's `fcalls_impl/secp256k1/glv.rs`): `a1 + b1·λ ≡ 0` and
    /// `a2 + b2·λ ≡ 0 (mod n)`, with `b1` negative and `b2 = a1`.
    pub(super) const A1: [u64; 2] = [0xE86C_90E4_9284_EB15, 0x3086_D221_A7D4_6BCD];
    pub(super) const MINUS_B1: [u64; 2] = [0x6F54_7FA9_0ABF_E4C3, 0xE443_7ED6_010E_8828];
    pub(super) const A2: [u64; 3] = [0x57C1_108D_9D44_CFD8, 0x14CA_50F7_A8E2_F3F6, 1];

    /// Without high zero limbs, as `bigint::compare` expects.
    pub(super) fn trim(mut value: bigint::Natural) -> bigint::Natural {
        while value.last() == Some(&0) {
            value.pop();
        }
        value
    }

    pub(super) fn add(a: &[u64], b: &[u64]) -> bigint::Natural {
        let mut sum = vec![0u64; a.len().max(b.len()) + 1];
        let mut carry = 0u128;
        for (index, limb) in sum.iter_mut().enumerate() {
            let total = u128::from(a.get(index).copied().unwrap_or(0))
                + u128::from(b.get(index).copied().unwrap_or(0))
                + carry;
            *limb = total as u64;
            carry = total >> 64;
        }
        trim(sum)
    }

    /// `a - b` for `a ≥ b`.
    fn sub(a: &[u64], b: &[u64]) -> bigint::Natural {
        let mut difference = a.to_vec();
        let mut borrow = false;
        for (index, limb) in difference.iter_mut().enumerate() {
            let (step, first) = limb.overflowing_sub(b.get(index).copied().unwrap_or(0));
            let (step, second) = step.overflowing_sub(u64::from(borrow));
            *limb = step;
            borrow = first || second;
        }
        assert!(!borrow, "a - b below zero");
        trim(difference)
    }

    /// `|a - b|` and whether `a < b`.
    fn signed_difference(a: &[u64], b: &[u64]) -> (bigint::Natural, u64) {
        match bigint::compare(&trim(a.to_vec()), &trim(b.to_vec())) {
            Ordering::Less => (sub(b, a), 1),
            _ => (sub(a, b), 0),
        }
    }

    /// `round(x / n)` for `x ≥ 0`: n is odd, so `x / n` is never halfway.
    fn round_div_n(x: &[u64]) -> bigint::Natural {
        bigint::div_rem(&add(&add(x, x), &N), &add(&N, &N)).0
    }

    fn four_limbs(value: &[u64]) -> Limbs {
        assert!(value.len() <= 4, "a magnitude past 4 limbs");
        let mut limbs = [0u64; 4];
        limbs[..value.len()].copy_from_slice(value);
        limbs
    }

    /// The producer's split (Babai rounding over its basis), then `LIE`'s change if any.
    pub unsafe fn guest_zisk_secp256k1_glv_hint(k: *const u64, out: *mut u64) {
        // SAFETY: the caller passes 4 readable limbs and 10 writable ones.
        let (k, out) = unsafe { (*k.cast::<Limbs>(), &mut *out.cast::<[u64; 10]>()) };
        let c1 = round_div_n(&bigint::mul(&A1, &k));
        let c2 = round_div_n(&bigint::mul(&MINUS_B1, &k));
        let (k1, sign1) =
            signed_difference(&k, &add(&bigint::mul(&c1, &A1), &bigint::mul(&c2, &A2)));
        let (k2, sign2) = signed_difference(&bigint::mul(&c1, &MINUS_B1), &bigint::mul(&c2, &A1));
        out[..4].copy_from_slice(&four_limbs(&k1));
        out[4..8].copy_from_slice(&four_limbs(&k2));
        out[8] = sign1;
        out[9] = sign2;
        match LIE.with(Cell::get) {
            Some(Lie::Magnitude1) => out[2] = 1,
            Some(Lie::Magnitude2) => out[6] = 1,
            Some(Lie::Sign1) => out[8] = 2,
            Some(Lie::Sign2) => out[9] = 2,
            Some(Lie::WrongK2) => out[4] ^= 1,
            Some(Lie::FlippedSign1) => out[8] ^= 1,
            None => {}
        }
    }

    fn natural(limbs: &Limbs) -> bigint::Natural {
        limbs.to_vec()
    }

    fn reduced(value: &[u64], m: &Limbs) -> Limbs {
        let mut out = [0u64; 4];
        for (limb, value) in out.iter_mut().zip(bigint::rem(value, m)) {
            *limb = value;
        }
        out
    }

    pub(super) fn mul_mod(a: &Limbs, b: &Limbs, m: &Limbs) -> Limbs {
        reduced(&bigint::mul(a, b), m)
    }

    fn add_mod(a: &Limbs, b: &Limbs, m: &Limbs) -> Limbs {
        let mut sum = natural(a);
        sum.push(0);
        let mut carry = 0u128;
        for (index, limb) in sum.iter_mut().enumerate() {
            let total = u128::from(*limb) + u128::from(b.get(index).copied().unwrap_or(0)) + carry;
            *limb = total as u64;
            carry = total >> 64;
        }
        reduced(&sum, m)
    }

    fn sub_mod(a: &Limbs, b: &Limbs, m: &Limbs) -> Limbs {
        add_mod(a, &super::negate(&reduced(b, m), m), m)
    }

    pub(super) fn pow_mod(base: &Limbs, exponent: &Limbs, m: &Limbs) -> Limbs {
        let be = |limbs: &Limbs| bigint::to_be_bytes(limbs, 32);
        let result = bigint::modexp(&be(base), &be(exponent), &be(m));
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&result);
        super::limbs(&bytes)
    }

    fn inverse(a: &Limbs, m: &Limbs) -> Limbs {
        pow_mod(a, &super::negate(&[2, 0, 0, 0], m), m)
    }

    pub(super) fn on_curve(point: &Point) -> bool {
        let x3 = mul_mod(&mul_mod(&point.x, &point.x, &P), &point.x, &P);
        super::less(&point.x, &P)
            && super::less(&point.y, &P)
            && mul_mod(&point.y, &point.y, &P) == add_mod(&x3, &[7, 0, 0, 0], &P)
    }

    pub unsafe fn syscall_secp256k1_add(sum: *mut Point, addend: *const Point) {
        // SAFETY: the caller passes two live points.
        let (p1, p2) = unsafe { (*sum, *addend) };
        trace(p1, Some(p2));
        assert!(
            on_curve(&p1) && on_curve(&p2),
            "secp256k1_add off the curve"
        );
        assert!(p1.x != p2.x, "secp256k1_add of two points with the same x");
        let slope = mul_mod(
            &sub_mod(&p2.y, &p1.y, &P),
            &inverse(&sub_mod(&p2.x, &p1.x, &P), &P),
            &P,
        );
        let x = sub_mod(&sub_mod(&mul_mod(&slope, &slope, &P), &p1.x, &P), &p2.x, &P);
        let y = sub_mod(&mul_mod(&slope, &sub_mod(&p1.x, &x, &P), &P), &p1.y, &P);
        // SAFETY: as above.
        unsafe { *sum = Point { x, y } };
    }

    pub unsafe fn syscall_secp256k1_dbl(point: *mut Point) {
        // SAFETY: the caller passes a live point.
        let p = unsafe { *point };
        trace(p, None);
        assert!(
            on_curve(&p) && p.y != [0; 4],
            "secp256k1_dbl of an invalid point"
        );
        let x_squared = mul_mod(&p.x, &p.x, &P);
        let slope = mul_mod(
            &mul_mod(&x_squared, &[3, 0, 0, 0], &P),
            &inverse(&add_mod(&p.y, &p.y, &P), &P),
            &P,
        );
        let x = sub_mod(&sub_mod(&mul_mod(&slope, &slope, &P), &p.x, &P), &p.x, &P);
        let y = sub_mod(&mul_mod(&slope, &sub_mod(&p.x, &x, &P), &P), &p.y, &P);
        // SAFETY: as above.
        unsafe { *point = Point { x, y } };
    }

    pub unsafe fn syscall_arith256(params: *mut Arith256) {
        // SAFETY: the caller passes a block of live operands.
        let (a, b, c) = unsafe { (*(*params).a, *(*params).b, *(*params).c) };
        let mut product = bigint::mul(&a, &b);
        product.resize(9, 0);
        let mut carry = 0u128;
        for (index, limb) in product.iter_mut().enumerate() {
            let total = u128::from(*limb) + u128::from(c.get(index).copied().unwrap_or(0)) + carry;
            *limb = total as u64;
            carry = total >> 64;
        }
        let (mut low, mut high) = ([0u64; 4], [0u64; 4]);
        low.copy_from_slice(&product[..4]);
        high.copy_from_slice(&product[4..8]);
        // SAFETY: as above.
        unsafe {
            *(*params).dl = low;
            *(*params).dh = high;
        }
    }

    pub unsafe fn lift_x_secp256k1_c(x: *const u8, y_is_odd: u8, point: *mut u64) -> u8 {
        // SAFETY: the caller passes 32 readable bytes.
        let x = super::limbs(unsafe { &*x.cast::<[u8; 32]>() });
        let x3 = mul_mod(&mul_mod(&x, &x, &P), &x, &P);
        let y_squared = add_mod(&x3, &[7, 0, 0, 0], &P);
        // (p + 1) / 4
        let exponent = [
            0xFFFF_FFFF_BFFF_FF0C,
            0xFFFF_FFFF_FFFF_FFFF,
            0xFFFF_FFFF_FFFF_FFFF,
            0x3FFF_FFFF_FFFF_FFFF,
        ];
        let mut y = pow_mod(&y_squared, &exponent, &P);
        if mul_mod(&y, &y, &P) != y_squared {
            return 0;
        }
        if (y[0] & 1) != u64::from(y_is_odd) {
            y = super::negate(&y, &P);
        }
        // SAFETY: the caller passes 8 writable limbs.
        unsafe { *point.cast::<Point>() = Point { x, y } };
        1
    }

    pub unsafe fn inv_fn_secp256k1_c(x: *const u64, result: *mut u64) {
        // SAFETY: the caller passes 4 limbs each way.
        let x = unsafe { *x.cast::<Limbs>() };
        assert!(x != [0; 4], "inverse of zero");
        // SAFETY: as above.
        unsafe { *result.cast::<Limbs>() = inverse(&x, &N) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Crypto, HostCrypto};
    use k256::elliptic_curve::sec1::ToSec1Point;
    use k256::{ProjectivePoint, Scalar};

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn random_limbs(state: &mut u64) -> Limbs {
        [next(state), next(state), next(state), next(state)]
    }

    fn bytes(limbs: &Limbs) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (chunk, limb) in out.chunks_exact_mut(8).zip(limbs.iter().rev()) {
            chunk.copy_from_slice(&limb.to_be_bytes());
        }
        out
    }

    fn k256_point(scalar: &Scalar) -> Point {
        let encoded = (ProjectivePoint::GENERATOR * scalar)
            .to_affine()
            .to_sec1_point(false);
        let raw = encoded.as_bytes();
        let mut x = [0u8; 32];
        let mut y = [0u8; 32];
        x.copy_from_slice(&raw[1..33]);
        y.copy_from_slice(&raw[33..65]);
        Point {
            x: limbs(&x),
            y: limbs(&y),
        }
    }

    /// `(n - 1) / 2`: a scalar above it is the negation of one below 2^255.
    const N_HALF: Limbs = [
        0xDFE9_2F46_681B_20A0,
        0x5D57_6E73_57A4_501D,
        0xFFFF_FFFF_FFFF_FFFF,
        0x7FFF_FFFF_FFFF_FFFF,
    ];
    /// libsecp256k1's `scalar_split_lambda` constants: `-λ`, `-b1`, `-b2`, and
    /// `g_i = round(2^384 · b_i / n)` for its own basis.
    const MINUS_LAMBDA: Limbs = [
        0xE0CF_C810_B512_83CF,
        0xA880_B9FC_8EC7_39C2,
        0x5AD9_E3FD_77ED_9BA4,
        0xAC9C_52B3_3FA3_CF1F,
    ];
    const MINUS_B1: Limbs = [0x6F54_7FA9_0ABF_E4C3, 0xE443_7ED6_010E_8828, 0, 0];
    const MINUS_B2: Limbs = [
        0xD765_CDA8_3DB1_562C,
        0x8A28_0AC5_0774_346D,
        0xFFFF_FFFF_FFFF_FFFE,
        0xFFFF_FFFF_FFFF_FFFF,
    ];
    const G1: Limbs = [
        0xE893_209A_45DB_B031,
        0x3DAA_8A14_71E8_CA7F,
        0xE86C_90E4_9284_EB15,
        0x3086_D221_A7D4_6BCD,
    ];
    const G2: Limbs = [
        0x1571_B4AE_8AC4_7F71,
        0x2212_08AC_9DF5_06C6,
        0x6F54_7FA9_0ABF_E4C4,
        0xE443_7ED6_010E_8828,
    ];

    /// libsecp256k1's `scalar_split_lambda`, an algorithm independent of the hint's producer:
    /// `c_i = round(k·g_i / 2^384)`, `k2 = c1·(-b1) + c2·(-b2)`, `k1 = k + k2·(-λ)`.
    fn reference_split(k: &Limbs) -> Split {
        let c1 = round_shift_384(k, &G1);
        let c2 = round_shift_384(k, &G2);
        let k2 = mul_add_mod(&c1, &MINUS_B1, &mul_add_mod(&c2, &MINUS_B2, &ZERO, &N), &N);
        let k1 = mul_add_mod(&k2, &MINUS_LAMBDA, k, &N);
        let (k1, negate1) = magnitude(&k1);
        let (k2, negate2) = magnitude(&k2);
        Split {
            k1: low_half(&k1).expect("libsecp256k1's k1 below 2^128"),
            negate1,
            k2: low_half(&k2).expect("libsecp256k1's k2 below 2^128"),
            negate2,
        }
    }

    /// `round(a·b / 2^384)` for `a, b < 2^256`.
    fn round_shift_384(a: &Limbs, b: &Limbs) -> Limbs {
        let (mut low, mut high) = (ZERO, ZERO);
        // SAFETY: five live, aligned operands.
        unsafe {
            syscall::syscall_arith256(&mut Arith256 {
                a,
                b,
                c: &ZERO,
                dl: &mut low,
                dh: &mut high,
            })
        };
        // Bits 384 and up are the high half's top two limbs; bit 383 rounds.
        let shifted = u128::from(high[2]) | (u128::from(high[3]) << 64);
        let (rounded, carry) = shifted.overflowing_add(u128::from(high[1] >> 63));
        [rounded as u64, (rounded >> 64) as u64, u64::from(carry), 0]
    }

    /// `x` or its negation modulo n, whichever is at most `(n - 1) / 2`, and whether it was
    /// negated.
    fn magnitude(x: &Limbs) -> (Limbs, bool) {
        if less(&N_HALF, x) {
            (negate(x, &N), true)
        } else {
            (*x, false)
        }
    }

    fn low_half(x: &Limbs) -> Option<u128> {
        (x[2] == 0 && x[3] == 0).then(|| u128::from(x[0]) | (u128::from(x[1]) << 64))
    }

    /// `(-1)^negate · half` modulo n.
    fn signed(half: u128, negate: bool) -> Limbs {
        let limbs = [half as u64, (half >> 64) as u64, 0, 0];
        if negate {
            super::negate(&limbs, &N)
        } else {
            limbs
        }
    }

    /// The hint words for a split.
    fn hint_of(split: &Split) -> [u64; 10] {
        let (k1, k2) = (split.k1, split.k2);
        [
            k1 as u64,
            (k1 >> 64) as u64,
            0,
            0,
            k2 as u64,
            (k2 >> 64) as u64,
            0,
            0,
            u64::from(split.negate1),
            u64::from(split.negate2),
        ]
    }

    /// A split as its signed halves, with zero always positive.
    fn halves(split: &Split) -> (u128, bool, u128, bool) {
        (
            split.k1,
            split.negate1 && split.k1 != 0,
            split.k2,
            split.negate2 && split.k2 != 0,
        )
    }

    fn scalar(limbs: &Limbs) -> Scalar {
        // Reduced modulo n by the caller.
        let mut value = Scalar::ZERO;
        for limb in limbs.iter().rev() {
            for _ in 0..4 {
                value *= Scalar::from(1u64 << 16);
            }
            value += Scalar::from(*limb);
        }
        value
    }

    #[test]
    fn the_constants_hold() {
        // 2 (n - 1) / 2 + 1 = n.
        let twice = {
            let mut sum = [0u64; 4];
            let mut carry = 0u128;
            for i in 0..4 {
                let total = u128::from(N_HALF[i]) * 2 + carry;
                sum[i] = total as u64;
                carry = total >> 64;
            }
            sum[0] += 1;
            sum
        };
        assert_eq!(twice, N);
        // φ(G) = [λ]G, so β is the cube root matching λ.
        let g = k256_point(&Scalar::ONE);
        let phi_g = k256_point(&scalar(&LAMBDA));
        assert_eq!(
            phi_g,
            Point {
                x: syscall::mul_mod(&BETA, &g.x, &P),
                y: g.y,
            }
        );
    }

    #[test]
    fn every_table_entry_is_its_multiple() {
        let two_128 = scalar(&[0, 0, 1, 0]);
        assert_eq!(G_TABLE[0], Point { x: ZERO, y: ZERO });
        assert_eq!(G128_TABLE[0], Point { x: ZERO, y: ZERO });
        for d in 1..G_TABLE.len() {
            let multiple = Scalar::from(d as u64);
            assert_eq!(G_TABLE[d], k256_point(&multiple), "[{d}]G");
            assert_eq!(
                G128_TABLE[d],
                k256_point(&(multiple * two_128)),
                "[{d}]2^128 G"
            );
        }
        assert_eq!(G_TABLE.len(), (1 << (RADIX_BITS - 1)) + 1);
        for (table, negated) in [(&G_TABLE, &G_TABLE_NEG), (&G128_TABLE, &G128_TABLE_NEG)] {
            assert_eq!(negated[0], Point { x: ZERO, y: ZERO });
            for d in 1..table.len() {
                let expected = Point {
                    x: table[d].x,
                    y: negate(&table[d].y, &P),
                };
                assert_eq!(negated[d], expected, "-[{d}]");
            }
        }
    }

    fn radix_sum(digits: &[i64; RADIX_DIGITS]) -> i128 {
        digits
            .iter()
            .enumerate()
            .map(|(j, digit)| i128::from(*digit) << (RADIX_BITS as usize * j))
            .sum()
    }

    #[test]
    fn radix_digits_sum_to_the_half() {
        let half = 1i64 << (RADIX_BITS - 1);
        let mut state = 0x12_u64;
        let mut cases = vec![
            0u128,
            1,
            u128::MAX,
            0x800,
            0x801,
            0x7FF,
            0xFFF,
            0x800_800_800_800_800_800_800_800_800_800,
            u128::MAX >> 1,
        ];
        cases.extend(
            (0..10_000).map(|_| u128::from(next(&mut state)) << 64 | u128::from(next(&mut state))),
        );
        for c in cases {
            let digits = radix_digits(c);
            assert!(
                digits.iter().all(|d| *d > -half && *d <= half),
                "{c:#x}: {digits:?}"
            );
            // The sum of the digits is c, which can exceed i128 for no c below 2^128.
            assert_eq!(radix_sum(&digits) as u128, c, "{c:#x}");
        }
    }

    #[test]
    fn naf_digits_are_odd_sparse_within_a_limb_and_sum_to_the_scalar() {
        let mut state = 0x34_u64;
        let mut cases = vec![
            0u128,
            1,
            2,
            15,
            16,
            17,
            31,
            u128::MAX,
            u128::MAX - 15,
            u128::from(u64::MAX),
            u128::from(u64::MAX) << 64,
            (u128::from(u64::MAX) << 64) | 0xF,
            1 << 127,
            1 << 64,
            (1 << 64) - 17,
            (1 << 127) | 0x1F,
            0x5555_5555_5555_5555_5555_5555_5555_5555,
            0xF800_0000_0000_0000_F800_0000_0000_0000,
        ];
        cases.extend(
            (0..20_000).map(|_| u128::from(next(&mut state)) << 64 | u128::from(next(&mut state))),
        );
        cases.extend((0..2000).map(|i| u128::from(next(&mut state)) << (i % 128)));
        for k in cases {
            let mut pairs = [[0i8; 2]; NAF_POSITIONS];
            let top = naf(k, &mut pairs, 1);
            assert!(
                pairs.iter().all(|pair| pair[0] == 0),
                "{k:#x}: the other slot"
            );
            let (entries, digits): (Vec<u8>, Vec<i8>) = pairs
                .iter()
                .enumerate()
                .filter(|(_, pair)| pair[1] != 0)
                .map(|(position, pair)| (position as u8, pair[1]))
                .unzip();
            // Exact: the positive and negative parts, each with a separate 2^128 bit.
            let (mut plus, mut minus) = ([0u128; 2], [0u128; 2]);
            for (index, (position, digit)) in entries.iter().zip(digits.iter()).enumerate() {
                let position = usize::from(*position);
                assert!(
                    digit % 2 != 0 && (-15..=15).contains(digit),
                    "{k:#x} at {position}"
                );
                if let Some(previous) = index.checked_sub(1).map(|i| usize::from(entries[i])) {
                    assert!(position > previous, "{k:#x}: positions out of order");
                    if position / 64 == previous / 64 || previous >= 64 {
                        assert!(
                            position - previous >= 5,
                            "{k:#x}: {previous} and {position}"
                        );
                    }
                }
                let part = if *digit > 0 { &mut plus } else { &mut minus };
                let term = u128::from(digit.unsigned_abs());
                if position == 128 {
                    part[1] += term;
                } else {
                    let (sum, overflow) = part[0].overflowing_add(term << position);
                    part[0] = sum;
                    part[1] += u128::from(overflow);
                }
            }
            let (low, borrow) = plus[0].overflowing_sub(minus[0]);
            assert_eq!(plus[1] - minus[1] - u128::from(borrow), 0, "{k:#x}");
            assert_eq!(low, k, "{k:#x}");
            assert_eq!(top, entries.last().map_or(0, |p| usize::from(*p)), "{k:#x}");
        }
    }

    /// The producer's basis spans the lattice of `(k1, k2)` with `k1 + k2·λ ≡ 0`, and Babai's
    /// rounding over it leaves `|k1| ≤ (|a1| + |a2|)/2` and `|k2| ≤ (|b1| + |b2|)/2`: both sums
    /// below 2^129, so an honest hint never fails the 2^128 bound.
    #[test]
    fn the_producers_basis_bounds_both_halves_below_2_128() {
        use crate::host::bigint;
        use syscall::{A1, A2, add};
        let producer_minus_b1 = syscall::MINUS_B1;
        let widen = |value: &[u64]| {
            let mut limbs = ZERO;
            limbs[..value.len()].copy_from_slice(value);
            limbs
        };
        let (a1, minus_b1, a2) = (widen(&A1), widen(&producer_minus_b1), widen(&A2));
        // a1 + b1·λ ≡ 0 and a2 + b2·λ ≡ 0, with b2 = a1.
        assert_eq!(syscall::mul_mod(&minus_b1, &LAMBDA, &N), a1);
        assert_eq!(syscall::mul_mod(&a1, &LAMBDA, &N), negate(&a2, &N));
        // det = a1·b2 - a2·b1 = n: the basis spans the whole lattice, so rounding over it is
        // Babai's.
        assert_eq!(
            add(
                &bigint::mul(&A1, &A1),
                &bigint::mul(&A2, &producer_minus_b1)
            ),
            N.to_vec()
        );
        assert!(bigint::bit_length(&add(&A1, &A2)) <= 129);
        assert!(bigint::bit_length(&add(&producer_minus_b1, &A1)) <= 129);
    }

    /// The hinted split against libsecp256k1's on random and edge scalars: both recombine to k,
    /// and where they differ, both give the same multiple of a point.
    #[test]
    fn the_hinted_split_recombines_and_agrees_with_libsecp256k1s() {
        let mut state = 0x56_u64;
        let n_minus_1 = negate(&[1, 0, 0, 0], &N);
        let mut cases = vec![
            ZERO,
            [1, 0, 0, 0],
            [2, 0, 0, 0],
            n_minus_1,
            negate(&[2, 0, 0, 0], &N),
            LAMBDA,
            negate(&LAMBDA, &N),
            [0, 0, 1, 0],
            [u64::MAX, u64::MAX, 0, 0],
            N_HALF,
            negate(&N_HALF, &N),
            G1,
            G2,
        ];
        // Near the basis vectors' first coordinates and their λ multiples, where a rounding
        // decision changes.
        let widen = |value: &[u64]| {
            let mut limbs = ZERO;
            limbs[..value.len()].copy_from_slice(value);
            limbs
        };
        for base in [
            widen(&syscall::A1),
            widen(&syscall::A2),
            widen(&syscall::MINUS_B1),
        ] {
            for multiple in [base, syscall::mul_mod(&base, &LAMBDA, &N)] {
                for value in [multiple, negate(&multiple, &N)] {
                    for delta in [0u64, 1, 2, u64::MAX] {
                        cases.push(mul_add_mod(&[delta, 0, 0, 0], &[1, 0, 0, 0], &value, &N));
                    }
                }
            }
        }
        // Every 2^i and its negation.
        for bit in 0..256 {
            let mut power = ZERO;
            power[bit / 64] = 1 << (bit % 64);
            if less(&power, &N) {
                cases.push(power);
                cases.push(negate(&power, &N));
            }
        }
        cases.extend((0..10_000).map(|_| random_limbs(&mut state)));
        let point = k256_point(&scalar(&[0x1234_5678, 0, 0, 0]));
        let u1 = random_limbs(&mut state);
        let u1 = if less(&u1, &N) { u1 } else { ZERO };
        let (mut checked, mut differ) = (0, 0);
        for k in cases {
            if !less(&k, &N) {
                continue;
            }
            let hinted = split(&k);
            let lambda_k2 = syscall::mul_mod(&signed(hinted.k2, hinted.negate2), &LAMBDA, &N);
            assert_eq!(
                mul_add_mod(
                    &lambda_k2,
                    &[1, 0, 0, 0],
                    &signed(hinted.k1, hinted.negate1),
                    &N
                ),
                k,
                "{k:x?}"
            );
            let reference = reference_split(&k);
            if halves(&hinted) != halves(&reference) {
                differ += 1;
                assert_eq!(
                    double_mul(&u1, &hinted, &point),
                    double_mul(&u1, &reference, &point),
                    "{k:x?}"
                );
            }
            checked += 1;
        }
        assert!(checked > 10_000);
        println!("{differ} of {checked} splits differ from libsecp256k1's");
    }

    /// `k = ±m1 ± m2·λ` with short halves splits back into exactly those halves and signs,
    /// zeros included: the rounding moves nothing when the halves are far below the basis.
    #[test]
    fn short_splits_come_back_with_their_signs() {
        let mut state = 0x57_u64;
        let mut magnitudes = vec![0u128, 1, 2, 1 << 64, (1 << 100) - 1];
        magnitudes.extend((0..6).map(|_| u128::from(next(&mut state)) << 30));
        for &m1 in &magnitudes {
            for &m2 in &magnitudes {
                for (negate1, negate2) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    let lambda_k2 = syscall::mul_mod(&signed(m2, negate2), &LAMBDA, &N);
                    let k = mul_add_mod(&lambda_k2, &[1, 0, 0, 0], &signed(m1, negate1), &N);
                    assert_eq!(
                        halves(&split(&k)),
                        (m1, negate1 && m1 != 0, m2, negate2 && m2 != 0),
                        "{m1:#x} {negate1} {m2:#x} {negate2}"
                    );
                }
            }
        }
    }

    /// A different split that passes the check, the honest one moved by the basis vector
    /// `(a1, b1)`, gives the same point: the check, not the producer, decides the output.
    #[test]
    fn any_split_that_passes_gives_the_same_point() {
        let mut state = 0x58_u64;
        let point = k256_point(&scalar(&[0x9876_5432, 0, 0, 0]));
        for _ in 0..20 {
            let (m1, m2) = (
                u128::from(next(&mut state)) << 20,
                u128::from(next(&mut state)) << 20,
            );
            let lambda_k2 = syscall::mul_mod(&signed(m2, true), &LAMBDA, &N);
            let k = mul_add_mod(&lambda_k2, &[1, 0, 0, 0], &signed(m1, false), &N);
            let honest = split(&k);
            assert_eq!(halves(&honest), (m1, false, m2, true));
            let a1 = u128::from(syscall::A1[0]) | (u128::from(syscall::A1[1]) << 64);
            let minus_b1 =
                u128::from(syscall::MINUS_B1[0]) | (u128::from(syscall::MINUS_B1[1]) << 64);
            // (m1 + a1) + (-m2 + b1)·λ = m1 - m2·λ + (a1 + b1·λ) ≡ k.
            let moved = Split {
                k1: m1 + a1,
                negate1: false,
                k2: m2 + minus_b1,
                negate2: true,
            };
            let accepted = checked_split(&k, &hint_of(&moved));
            assert_eq!(halves(&accepted), halves(&moved));
            let u1 = random_limbs(&mut state);
            let u1 = if less(&u1, &N) { u1 } else { ZERO };
            assert_eq!(
                double_mul(&u1, &accepted, &point),
                double_mul(&u1, &honest, &point)
            );
        }
        // A negative zero is zero.
        let k = [7, 0, 0, 0];
        let mut hint = hint_of(&split(&k));
        assert_eq!(hint[4..8], [0; 4]);
        hint[9] = 1;
        assert_eq!(halves(&checked_split(&k, &hint)), (7, false, 0, false));
    }

    /// `negate_y` is `negate` modulo p on every y a finite point can have: 1, p - 1, limbs at
    /// their extremes, where the borrow runs through the complemented limbs, and random values.
    #[test]
    fn negating_a_y_coordinate_matches_negate_modulo_p() {
        let mut state = 0x9e9_u64;
        let p_minus_1 = negate(&[1, 0, 0, 0], &P);
        let mut ys = vec![
            [1, 0, 0, 0],
            p_minus_1,
            [P[0], 0, 0, 0],
            [P[0] + 1, 0, 0, 0],
            [u64::MAX, 0, 0, 0],
            [0, 1, 0, 0],
            [0, 0, 0, 1],
            [0, u64::MAX, u64::MAX, u64::MAX >> 1],
            [P[0] - 1, u64::MAX, u64::MAX, u64::MAX],
            G_TABLE[1].y,
        ];
        ys.extend((0..10_000).map(|_| {
            let y = random_limbs(&mut state);
            if less(&y, &P) && y != ZERO {
                y
            } else {
                [y[0] | 1, y[1], y[2], 0]
            }
        }));
        for y in ys {
            assert_eq!(negate_y(&y), negate(&y, &P), "{y:x?}");
        }
    }

    /// A sum cancelled inside the chain, with an addition still due at its position. With R = G,
    /// k1 = 2^125 + 3·2^119 negated has NAF digits -1 at 125 and -3 at 119, and u1's G digits are
    /// 33 at 120, 2048 at 108 and, in its high half, 5 at 108: the sum is G entering the chain at
    /// 119, and at 108 it is 4096·G - 6144·G before u1's low digit adds 2048·G, which cancels it.
    /// The high digit still adds 5·2^128·G there, and the key is that doubled 108 times.
    #[test]
    fn a_sum_cancelled_inside_the_chain_resumes_with_the_rest_of_its_position() {
        let low = (33u128 << 120) | (2048 << 108);
        let high = 5u128 << 108;
        let u1 = [
            low as u64,
            (low >> 64) as u64,
            high as u64,
            (high >> 64) as u64,
        ];
        let split = Split {
            k1: (1 << 125) | (3 << 119),
            negate1: true,
            k2: 0,
            negate2: false,
        };
        let g = G_TABLE[1];
        let expected = k256_point(&scalar(&[0, 0, 0, 5 << (236 - 192)]));
        let reference = traced(|| reference_double_mul(&u1, &split, &g));
        let scheduled = traced(|| double_mul(&u1, &split, &g));
        assert_eq!(reference.0, Some(expected));
        assert_eq!(scheduled, reference);
    }

    /// One position carrying all four of the ladder's additions, k1's and k2's R-table entries and
    /// both G digits, at the bottom, inside and at the top of u1's radix positions, with every
    /// sign of the halves: the result is `u1·G + ((-1)^n1·k1 + (-1)^n2·k2·λ)·R`.
    #[test]
    fn a_position_with_every_addition_gives_the_sum() {
        let r_scalar = [0x9876_5432, 0, 0, 0];
        let point = k256_point(&scalar(&r_scalar));
        for position in [0u32, 12, 60, 120] {
            for (multiple, negate1, negate2) in
                [(1u128, false, false), (3, true, false), (5, false, true)]
            {
                let half = multiple << position;
                let u1 = [
                    half as u64,
                    (half >> 64) as u64,
                    half as u64,
                    (half >> 64) as u64,
                ];
                let split = Split {
                    k1: half,
                    negate1,
                    k2: half,
                    negate2,
                };
                let k = mul_add_mod(&signed(half, negate2), &LAMBDA, &signed(half, negate1), &N);
                let total = mul_add_mod(&k, &r_scalar, &u1, &N);
                assert_eq!(
                    double_mul(&u1, &split, &point),
                    Some(k256_point(&scalar(&total))),
                    "{position} {multiple} {negate1} {negate2}"
                );
            }
        }
    }

    /// A plain position-by-position ladder, the reference the scheduled one is checked against: at
    /// every position from the top, a doubling and then any of k1's, k2's and the G parts'
    /// additions.
    fn reference_double_mul(u1: &Limbs, split: &Split, r: &Point) -> Option<Point> {
        reference_ladder(u1, split, r, &mut Cancellations::default())
    }

    /// Where the reference's sum went from a finite point to infinity, as the position and the
    /// addition, counted as [`Ladder::resume`] takes them (1 to 4: k1's entry, k2's, the low and
    /// the high G digit); and whether the sum was finite after position 120's additions, where
    /// the scheduled ladder leaves its flagged blocks.
    #[derive(Debug, Default)]
    struct Cancellations {
        at: Vec<(usize, u8)>,
        finite_at_120: bool,
    }

    /// [`reference_double_mul`], noting its [`Cancellations`].
    fn reference_ladder(
        u1: &Limbs,
        split: &Split,
        r: &Point,
        cancellations: &mut Cancellations,
    ) -> Option<Point> {
        let g_low = radix_digits(u128::from(u1[0]) | (u128::from(u1[1]) << 64));
        let g_high = radix_digits(u128::from(u1[2]) | (u128::from(u1[3]) << 64));
        let mut digits = [[0i8; 2]; NAF_POSITIONS];
        let top1 = naf(split.k1, &mut digits, 0);
        let top2 = naf(split.k2, &mut digits, 1);
        let tables = naf_tables(r);
        let entry = |first_table: usize, negate: bool, digit: i8| {
            let table = first_table + (usize::from(digit < 0) ^ usize::from(negate));
            tables[table * 8 + usize::from(digit.unsigned_abs() >> 1)]
        };
        let g_top = (0..RADIX_DIGITS)
            .rev()
            .find(|j| g_low[*j] != 0 || g_high[*j] != 0)
            .unwrap_or(0);
        let mut sum = *r;
        let mut at_infinity = true;
        for position in (0..=top1.max(top2).max(g_top * RADIX_BITS as usize)).rev() {
            if !at_infinity {
                // SAFETY: a finite point.
                unsafe { syscall::syscall_secp256k1_dbl(&mut sum) };
            }
            let [first, second] = digits[position];
            let mut finite = !at_infinity;
            let mut note = |stage: u8, at_infinity: bool| {
                if finite && at_infinity {
                    cancellations.at.push((position, stage));
                }
                finite = !at_infinity;
            };
            if first != 0 {
                add(&mut sum, &mut at_infinity, &entry(0, split.negate1, first));
                note(1, at_infinity);
            }
            if second != 0 {
                add(&mut sum, &mut at_infinity, &entry(2, split.negate2, second));
                note(2, at_infinity);
            }
            if position % RADIX_BITS as usize == 0 {
                let j = position / RADIX_BITS as usize;
                add_table(
                    &mut sum,
                    &mut at_infinity,
                    (&G_TABLE, &G_TABLE_NEG),
                    g_low[j],
                );
                note(3, at_infinity);
                add_table(
                    &mut sum,
                    &mut at_infinity,
                    (&G128_TABLE, &G128_TABLE_NEG),
                    g_high[j],
                );
                note(4, at_infinity);
            }
            if position == 120 {
                cancellations.finite_at_120 = !at_infinity;
            }
        }
        (!at_infinity).then_some(sum)
    }

    /// `double_mul` and its curve syscalls, in order with their operands.
    fn traced(run: impl FnOnce() -> Option<Point>) -> (Option<Point>, syscall::Trace) {
        syscall::TRACE.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
        let result = run();
        let list = syscall::TRACE
            .with(|trace| trace.borrow_mut().take())
            .unwrap_or_default();
        (result, list)
    }

    /// The scheduled ladder makes the reference's curve syscalls, the same operations on the same
    /// operands in the same order, so it gives the same point and costs the same curve work on
    /// every input, the worst included. Over edge scalars (0, 1, n - 1, ±2^i, the halves' extremes),
    /// both signs of each half, R at the tables' bases (G, φ(G), 2^128 G, where sums collide with
    /// entries) and at random, and random scalars.
    #[test]
    fn the_scheduled_ladder_makes_the_reference_ladders_syscalls() {
        let mut state = 0x1add_u64;
        let n_minus_1 = negate(&[1, 0, 0, 0], &N);
        let mut scalars = vec![ZERO, [1, 0, 0, 0], n_minus_1, N_HALF];
        for i in (0..256).step_by(7) {
            let power = signed(1u128 << (i % 128), false);
            let power = if i >= 128 {
                [0, 0, power[0], power[1]]
            } else {
                power
            };
            scalars.push(power);
            scalars.push(negate(&power, &N));
        }
        scalars.extend((0..20).map(|_| {
            let k = random_limbs(&mut state);
            if less(&k, &N) { k } else { negate(&k, &N) }
        }));
        let magnitudes = [
            0u128,
            1,
            15,
            16,
            17,
            u128::MAX,
            1 << 127,
            (1 << 64) - 1,
            1 << 64,
        ];
        let mut splits: Vec<Split> = Vec::new();
        for (index, k1) in magnitudes.iter().enumerate() {
            for k2 in magnitudes.iter().skip(index % 3) {
                for (negate1, negate2) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    splits.push(Split {
                        k1: *k1,
                        negate1,
                        k2: *k2,
                        negate2,
                    });
                }
            }
        }
        for _ in 0..20 {
            let k = random_limbs(&mut state);
            splits.push(split(&if less(&k, &N) { k } else { negate(&k, &N) }));
        }
        let points = [
            G_TABLE[1],
            Point {
                x: G_TABLE[1].x,
                y: negate(&G_TABLE[1].y, &P),
            },
            k256_point(&scalar(&LAMBDA)),
            G128_TABLE[1],
            G_TABLE[3],
            k256_point(&scalar(&[0x9876_5432, 0, 0, 0])),
        ];
        for (index, u1) in scalars.iter().enumerate() {
            for (count, split) in splits.iter().enumerate().skip(index % 7).step_by(7) {
                let point = &points[(index + count) % points.len()];
                let reference = traced(|| reference_double_mul(u1, split, point));
                let scheduled = traced(|| double_mul(u1, split, point));
                assert_eq!(
                    scheduled,
                    reference,
                    "{u1:x?} {:?} {point:x?}",
                    halves(split)
                );
            }
        }
        // Sums that reach infinity: with R = G, u1 = -k cancels k·R at the last addition, and
        // u1 = -k + 2^i leaves a cancellation where the low terms meet.
        for (index, k) in scalars.iter().enumerate() {
            let split = split(k);
            let minus_k = negate(k, &N);
            let low = signed(1u128 << (index % 120), false);
            let near = mul_add_mod(&minus_k, &[1, 0, 0, 0], &low, &N);
            for u1 in [minus_k, near] {
                let reference = traced(|| reference_double_mul(&u1, &split, &G_TABLE[1]));
                let scheduled = traced(|| double_mul(&u1, &split, &G_TABLE[1]));
                assert_eq!(scheduled, reference, "{u1:x?} {:?}", halves(&split));
            }
            assert_eq!(double_mul(&minus_k, &split, &G_TABLE[1]), None, "{k:x?}");
        }
    }

    /// Sums the ladder takes through infinity, at every position where an addition of each kind
    /// can cancel the sum, with each sign of R. The additions at and above `position` are those
    /// of `X = A·2^position + t`'s digits, from a half and from u1 shifted by `e`, with t below
    /// 2^(position - 16) so that both recodings give `A·2^position` there; their tables differ
    /// only in sign, so the sum cancels at the last of those additions. A low G digit cancels
    /// k1's entries (R = ±G), or k1's and k2's together (R = ±φ(G), as λ + λ² = -1), at each radix
    /// position, and a high one cancels k1's with R = ±2^128·G. k1's or k2's entry cancels the G
    /// digits `e` above, at the next radix position, with R = ±2^e·G or the point whose φ that
    /// is; with R = ±G or ±φ(G) no k1 or k2 entry can, since the G digits above a position add up
    /// to an even multiple there and a NAF digit is odd. A is 1, 3 or 15, so that the cancellation
    /// comes among the case's first additions (at a radix position, the first one's P + (-P)), or
    /// random, so that it comes inside the chain; additions are due after it at its position and
    /// below.
    #[test]
    fn sums_through_infinity_give_the_reference_ladders_syscalls() {
        let mut state = 0x00ca_9ce1_u64;
        let mut random = |bits: usize| {
            let value = (u128::from(next(&mut state)) << 64) | u128::from(next(&mut state));
            if bits == 0 { 0 } else { value >> (128 - bits) }
        };
        let lambda_squared = mul_add_mod(&LAMBDA, &LAMBDA, &ZERO, &N);
        // Whether a cancellation at each addition was seen from the flagged blocks or the chain.
        let mut seen = [[false; 2]; 5];
        for position in 0..=120usize {
            let radix = position % RADIX_BITS as usize == 0;
            let tail_bits = position.saturating_sub(16);
            // (addition that cancels, R as a multiple of G before its sign, the half X goes to)
            let mut kinds: Vec<(u8, Limbs, usize)> = Vec::new();
            let e = RADIX_BITS as usize - position % RADIX_BITS as usize;
            if position < 120 {
                kinds.push((1, [1 << e, 0, 0, 0], 0));
                let rotated = mul_add_mod(&lambda_squared, &[1 << e, 0, 0, 0], &ZERO, &N);
                kinds.push((2, rotated, 1));
            }
            if radix {
                kinds.push((3, [1, 0, 0, 0], 0));
                kinds.push((3, LAMBDA, 2));
                kinds.push((4, [0, 0, 1, 0], 0));
            }
            for (stage, multiple, half) in kinds {
                let shift = if stage <= 2 { e } else { 0 };
                for (index, negative) in [false, true, false, true].into_iter().enumerate() {
                    let bits = 128 - position - shift;
                    let a = if index < 2 {
                        [1u128, 3, 15][(position + index) % 3]
                    } else {
                        random(bits) | 1
                    };
                    let x = (a << position) | random(tail_bits);
                    let r_scalar = if negative {
                        negate(&multiple, &N)
                    } else {
                        multiple
                    };
                    let r = k256_point(&scalar(&r_scalar));
                    // k1's cancellation leaves k2's entry due at its position.
                    let due = if stage == 1 { 1 << position } else { 0 };
                    let (k1, negate1, k2, negate2) = match half {
                        0 => (x, !negative, due | random(tail_bits), index == 1),
                        1 => (random(tail_bits), index == 2, x, !negative),
                        _ => (x, negative, x, negative),
                    };
                    let split = Split {
                        k1,
                        negate1,
                        k2,
                        negate2,
                    };
                    let digit_high = match (radix, position) {
                        (false, _) => 0,
                        (true, 120) => random(7) + 1,
                        (true, _) => random(11) + 1,
                    };
                    let (low, high) = match stage {
                        4 => (random(tail_bits), x),
                        _ => (x << shift, (digit_high << position) | random(tail_bits)),
                    };
                    let u1 = [
                        low as u64,
                        (low >> 64) as u64,
                        high as u64,
                        (high >> 64) as u64,
                    ];
                    let k = mul_add_mod(&signed(k2, negate2), &LAMBDA, &signed(k1, negate1), &N);
                    let total = mul_add_mod(&k, &r_scalar, &u1, &N);
                    let expected = (total != ZERO).then(|| k256_point(&scalar(&total)));
                    let case =
                        format!("{position} {stage} {negative} {u1:x?} {:?}", halves(&split));
                    let mut cancellations = Cancellations::default();
                    let reference =
                        traced(|| reference_ladder(&u1, &split, &r, &mut cancellations));
                    assert!(
                        cancellations.at.contains(&(position, stage)),
                        "{case}: {cancellations:?}"
                    );
                    assert_eq!(reference.0, expected, "{case}");
                    assert_eq!(traced(|| double_mul(&u1, &split, &r)), reference, "{case}");
                    let chain = position < 120 && cancellations.finite_at_120;
                    seen[usize::from(stage)][usize::from(chain)] = true;
                }
            }
        }
        assert!(seen[1..].iter().all(|both| both[0] && both[1]), "{seen:?}");
    }

    /// A single addition at the top, at each position the ladder can start from: k1's or k2's
    /// entry at every position from 0 to 127, with each sign of its half, and a G digit at each of
    /// u1's radix positions in either half (2049 carries, leaving -2047 below a top digit of 1).
    /// Every other case has additions at 0 below the top one.
    #[test]
    fn a_single_top_addition_at_every_position_gives_the_reference_ladders_syscalls() {
        let r_scalar = [0x5eed_1234_5678, 0, 0, 0];
        let r = k256_point(&scalar(&r_scalar));
        let mut cases: Vec<(Limbs, Split)> = Vec::new();
        for position in 0..128usize {
            let digit = [1u128, 3, 5, 7, 9, 11, 13, 15][position % 8];
            let digit = if position + (128 - digit.leading_zeros() as usize) <= 128 {
                digit
            } else {
                1
            };
            let below = position > 0 && position % 2 == 0;
            for (slot, negate) in [(0, false), (0, true), (1, false), (1, true)] {
                let (top, other) = (digit << position, u128::from(below));
                let (k1, negate1, k2, negate2) = if slot == 0 {
                    (top, negate, other, false)
                } else {
                    (other, false, top, negate)
                };
                let u1 = if below { [1, 0, 0, 0] } else { ZERO };
                cases.push((
                    u1,
                    Split {
                        k1,
                        negate1,
                        k2,
                        negate2,
                    },
                ));
            }
        }
        for j in 0..RADIX_DIGITS {
            for digit in [1u128, 2048, 2049] {
                let value = digit << (j * RADIX_BITS as usize);
                if value >> (j * RADIX_BITS as usize) != digit {
                    continue;
                }
                let none = || Split {
                    k1: 0,
                    negate1: false,
                    k2: 0,
                    negate2: false,
                };
                cases.push(([value as u64, (value >> 64) as u64, 0, 0], none()));
                cases.push(([0, 0, value as u64, (value >> 64) as u64], none()));
            }
        }
        for (u1, split) in &cases {
            let k = mul_add_mod(
                &signed(split.k2, split.negate2),
                &LAMBDA,
                &signed(split.k1, split.negate1),
                &N,
            );
            let total = mul_add_mod(&k, &r_scalar, u1, &N);
            let case = format!("{u1:x?} {:?}", halves(split));
            let reference = traced(|| reference_double_mul(u1, split, &r));
            assert_eq!(reference.0, Some(k256_point(&scalar(&total))), "{case}");
            assert_eq!(traced(|| double_mul(u1, split, &r)), reference, "{case}");
        }
    }

    /// Each lie halts the recovery, through the check's own halt, before any key comes out.
    #[test]
    fn a_lying_glv_hint_halts() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use syscall::{LIE, Lie};
        let mut state = 0xEF_u64;
        let (msg, sig, id) = loop {
            let k = random_limbs(&mut state);
            let point = k256_point(&scalar(&k));
            let s = random_limbs(&mut state);
            if less(&k, &N) && less(&point.x, &N) && is_scalar(&s) {
                let msg = bytes(&random_limbs(&mut state));
                break (msg, signature(&point.x, &s), (point.y[0] & 1) as u8);
            }
        };
        let Recovery::Key(honest) = recover(&msg, &sig, id) else {
            panic!("the honest hint recovers a key");
        };
        for lie in [
            Lie::Magnitude1,
            Lie::Magnitude2,
            Lie::Sign1,
            Lie::Sign2,
            Lie::WrongK2,
            Lie::FlippedSign1,
        ] {
            LIE.with(|cell| cell.set(Some(lie)));
            let outcome = catch_unwind(AssertUnwindSafe(|| recover(&msg, &sig, id)));
            LIE.with(|cell| cell.set(None));
            let error = outcome.err().unwrap_or_else(|| panic!("{lie:?} halts"));
            let message = error.downcast_ref::<&str>().copied().unwrap_or_default();
            assert_eq!(message, "secp256k1's GLV hint failed its check", "{lie:?}");
        }
        assert!(matches!(recover(&msg, &sig, id), Recovery::Key(key) if key == honest));
    }

    #[test]
    fn additions_double_and_cancel() {
        let g = G_TABLE[1];
        let two_g = G_TABLE[2];
        let (mut sum, mut at_infinity) = (g, true);
        add(&mut sum, &mut at_infinity, &g);
        assert_eq!((sum, at_infinity), (g, false));
        add(&mut sum, &mut at_infinity, &g);
        assert_eq!((sum, at_infinity), (two_g, false));
        add(
            &mut sum,
            &mut at_infinity,
            &Point {
                x: two_g.x,
                y: negate(&two_g.y, &P),
            },
        );
        assert!(at_infinity);
        add(&mut sum, &mut at_infinity, &G_TABLE[3]);
        assert_eq!((sum, at_infinity), (G_TABLE[3], false));
        add_table(&mut sum, &mut at_infinity, (&G_TABLE, &G_TABLE_NEG), -3);
        assert!(at_infinity);
        add_table(&mut sum, &mut at_infinity, (&G_TABLE, &G_TABLE_NEG), 0);
        assert!(at_infinity);
    }

    /// Ours, through the syscall models, against the host arm (k256).
    fn check(msg: &[u8; 32], sig: &[u8; 64], recovery_id: u8) {
        let expected = HostCrypto.secp256k1_recover(&crate::B256(*msg), sig, recovery_id);
        let actual = match recover(msg, sig, recovery_id) {
            Recovery::Key(key) => {
                let hash = HostCrypto.keccak256(&key);
                Some(crate::Address::from_slice(&hash.0[12..]).expect("20 bytes"))
            }
            Recovery::Rejected => None,
        };
        assert_eq!(
            actual,
            expected,
            "msg {} sig {} id {recovery_id}",
            primitives::hex::encode(msg),
            primitives::hex::encode(sig)
        );
    }

    fn signature(r: &Limbs, s: &Limbs) -> [u8; 64] {
        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&bytes(r));
        sig[32..].copy_from_slice(&bytes(s));
        sig
    }

    #[test]
    fn random_recoveries_match_the_host_arm() {
        let mut state = 0x78_u64;
        for case in 0..400 {
            let mut r = random_limbs(&mut state);
            let mut s = random_limbs(&mut state);
            // Mostly valid scalars; every eighth case keeps whatever was drawn.
            if case % 8 != 0 {
                r[3] &= 0x7FFF_FFFF_FFFF_FFFF;
                s[3] &= 0x7FFF_FFFF_FFFF_FFFF;
            }
            let msg = bytes(&random_limbs(&mut state));
            check(&msg, &signature(&r, &s), (case % 2) as u8);
        }
    }

    #[test]
    fn edge_scalars_and_ids_match_the_host_arm() {
        let mut state = 0x9A_u64;
        let n_minus_1 = negate(&[1, 0, 0, 0], &N);
        let n_plus_1 = {
            let mut value = N;
            value[0] += 1;
            value
        };
        let g = G_TABLE[1];
        let phi_g = k256_point(&scalar(&LAMBDA));
        // r values: the scalars' edges, and x-coordinates of G, φ(G) and 2^128 G (the tables'
        // bases, where the sum collides with a table entry), when below n.
        let mut rs = vec![
            ZERO,
            [1, 0, 0, 0],
            n_minus_1,
            N,
            n_plus_1,
            g.x,
            phi_g.x,
            G128_TABLE[1].x,
        ];
        rs.push(random_limbs(&mut state));
        let mut ss = vec![
            ZERO,
            [1, 0, 0, 0],
            n_minus_1,
            N,
            n_plus_1,
            N_HALF,
            negate(&N_HALF, &N),
        ];
        ss.push(random_limbs(&mut state));
        let zs = [ZERO, N, n_minus_1, [1, 0, 0, 0], random_limbs(&mut state)];
        for r in &rs {
            for s in ss.iter().chain([r]) {
                for z in &zs {
                    for id in [0u8, 1, 2, 255] {
                        check(&bytes(z), &signature(r, s), id);
                    }
                }
            }
        }
    }

    #[test]
    fn a_high_s_recovers_a_key_on_both_arms() {
        // ECRECOVER accepts s above n/2; only transactions refuse it, in their own check.
        let mut state = 0xDE_u64;
        for _ in 0..50 {
            let k = random_limbs(&mut state);
            if !less(&k, &N) {
                continue;
            }
            let point = k256_point(&scalar(&k));
            if !less(&point.x, &N) {
                continue;
            }
            let mut s = random_limbs(&mut state);
            s[3] |= 0x8000_0000_0000_0000;
            if !less(&s, &N) {
                continue;
            }
            assert!(less(&N_HALF, &s));
            let msg = bytes(&random_limbs(&mut state));
            let id = (point.y[0] & 1) as u8;
            let sig = signature(&point.x, &s);
            assert!(matches!(recover(&msg, &sig, id), Recovery::Key(_)));
            assert!(
                HostCrypto
                    .secp256k1_recover(&crate::B256(msg), &sig, id)
                    .is_some()
            );
            check(&msg, &sig, id);
        }
    }

    #[test]
    fn a_sum_at_infinity_recovers_no_key() {
        // Q = u1 G + u2 R = O when R = [k]G and z = s·k (mod n): u1 = -z/r = -s k/r, u2 = s/r.
        let mut state = 0xBC_u64;
        let mut found = 0;
        for _ in 0..200 {
            let k = random_limbs(&mut state);
            let k = if less(&k, &N) { k } else { continue };
            let point = k256_point(&scalar(&k));
            if !less(&point.x, &N) {
                continue;
            }
            let s = {
                let mut s = random_limbs(&mut state);
                s[3] &= 0x7FFF_FFFF_FFFF_FFFF;
                s
            };
            let z = syscall::mul_mod(&s, &k, &N);
            let id = (point.y[0] & 1) as u8;
            assert!(matches!(
                recover(&bytes(&z), &signature(&point.x, &s), id),
                Recovery::Rejected
            ));
            check(&bytes(&z), &signature(&point.x, &s), id);
            found += 1;
        }
        assert!(found > 100);
    }
}
