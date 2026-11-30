//! MODEXP for a modulus below 2^384 on ziskos's modular multiply-add syscalls, `d = (a * b + c)
//! mod module` on little-endian limbs (the inputs need not be reduced, the module must not be
//! zero), one syscall per square or multiply: `syscall_arith256_mod` on four limbs for a modulus
//! of up to 32 bytes, `syscall_arith384_mod` on six for one of 33 to 48, about 2.7K of cost
//! each under ziskemu, the four-limb one about three quarters of that. `zkvm_modexp` spends
//! about 4.3K per product on a modulus below 2^256 (one `arith256_mod` and its glue) and about
//! 86K above it (its long path, 256-bit limbs with a hinted division after every product). A
//! modulus of 0 or 1 gives zeros without a call; one of 2^384 or more takes `modexp_long`.
//!
//! The power takes the exponent's bits one at a time below 16 bits, in fixed windows of 2 bits
//! below 85 and of 4 bits from there: for a random exponent of each length, the fewest products.
//!
//! The ZisK hints ROM reads each `arith384_mod` result from the hints stream (6 words), which
//! `zkvm_modexp`'s built-in hint does not cover, so a hints producer must emit them per call.
//! It recomputes `arith256_mod` instead (`ARITH256MOD_RESULTS` is off in ziskos).
//!
//! Compiled on the host under `cfg(test)` against a model of the syscalls, so a test can check
//! it against the host arm.

use core::mem::MaybeUninit;

/// The longest modulus, in bytes, on `arith256_mod`; longer ones up to [`LIMBS_BYTES`] take
/// `arith384_mod`.
const SHORT_BYTES: usize = 32;
const LIMBS_BYTES: usize = 48;

/// Exponents of this many bits or more take 2-bit windows, and of [`FOUR_BIT_WINDOWS_FROM`] or
/// more 4-bit ones. A random exponent of `bits` costs about `bits / 2` products in binary,
/// `3 bits / 8 + 2` in 2-bit windows and `15 bits / 64 + 14` in 4-bit ones, on top of the same
/// squarings.
const TWO_BIT_WINDOWS_FROM: usize = 16;
const FOUR_BIT_WINDOWS_FROM: usize = 85;

/// ziskos's `SyscallArith256ModParams` (N = 4) and `SyscallArith384ModParams` (N = 6,
/// `syscalls/arith{256,384}_mod.rs`), with pointers in place of its references. The block and
/// every operand must be 8-aligned; `[u64; N]` is.
#[repr(C)]
struct ArithMod<const N: usize> {
    a: *const [u64; N],
    b: *const [u64; N],
    c: *const [u64; N],
    module: *const [u64; N],
    d: *mut [u64; N],
}

/// `base ^ exponent mod modulus`, big-endian, written to the end of `out`, which holds zeros and
/// is as long as the modulus operand (at most 48 bytes carry the result, which is below the
/// modulus); `false`, with `out` untouched, for a modulus of 2^384 or more, which this path
/// leaves to `modexp_long`.
pub fn modexp(base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
    let Some(first) = modulus.iter().position(|byte| *byte != 0) else {
        // Modulo 0 the spec answers zeros, and the syscalls refuse a zero module.
        return true;
    };
    let significant = modulus.get(first..).unwrap_or_default();
    if significant.len() > LIMBS_BYTES {
        return false;
    }
    let exponent = match exponent.iter().position(|byte| *byte != 0) {
        Some(first) => exponent.get(first..).unwrap_or_default(),
        None => &[],
    };
    if significant.len() <= SHORT_BYTES {
        write(&modular_power::<4>(base, exponent, significant), out);
    } else {
        write(&modular_power::<6>(base, exponent, significant), out);
    }
    true
}

/// `result`'s big-endian bytes at the end of `out`, a limb at a time: `out` is at least as long
/// as the result's significant bytes, since the result is below the modulus `out` is as long as.
fn write<const N: usize>(result: &[u64; N], out: &mut [u8]) {
    let (head, words) = out.as_rchunks_mut::<8>();
    let mut limbs = result.iter();
    for word in words.iter_mut().rev() {
        let Some(limb) = limbs.next() else {
            return;
        };
        *word = limb.to_be_bytes();
    }
    if let Some(limb) = limbs.next() {
        let bytes = limb.to_be_bytes();
        head.copy_from_slice(bytes.get(8 - head.len()..).unwrap_or_default());
    }
}

/// `base ^ exponent mod modulus` for a modulus of at most `8 N` bytes, the first not zero, and an
/// exponent without leading zero bytes.
fn modular_power<const N: usize>(base: &[u8], exponent: &[u8], modulus: &[u8]) -> [u64; N] {
    let module = limbs::<N>(modulus);
    let one = const { one::<N>() };
    if module == one {
        // Modulo 1 every power is 0, x^0 included.
        return [0; N];
    }
    if exponent.is_empty() {
        // x^0 is 1, and the modulus is above 1.
        return one;
    }
    let base = reduce(base, &module);
    // 0 and 1 are their own powers; the squarings would cost as much as any other base's.
    if base == [0; N] || base == one {
        return base;
    }
    let leading = exponent
        .first()
        .map_or(0, |byte| byte.leading_zeros() as usize);
    let bits = exponent.len().saturating_mul(8).saturating_sub(leading);
    if bits == 1 {
        // x^1 is x, and the binary loop would still walk its byte bit by bit.
        return base;
    }
    if bits >= FOUR_BIT_WINDOWS_FROM {
        power_by_windows::<N, 4, 16>(&base, exponent, &module)
    } else if bits >= TWO_BIT_WINDOWS_FROM {
        power_by_windows::<N, 2, 4>(&base, exponent, &module)
    } else {
        power_by_bits(&base, exponent, &module)
    }
}

/// `base ^ exponent mod module` for an exponent whose first byte is not zero, a reduced base and
/// a module above 1, by square and multiply from the exponent's top set bit.
///
/// Inlined, as is `power_by_windows`: LLVM outlines some widths depending on code elsewhere, and
/// the call's register saves cost about 15 steps per MODEXP, as much as the shortest powers gain.
#[inline(always)]
fn power_by_bits<const N: usize>(base: &[u64; N], exponent: &[u8], module: &[u64; N]) -> [u64; N] {
    let zero = [0u64; N];
    let mut result = *base;
    let at = &raw mut result;
    // Both blocks write over an operand they read. Every implementation reads all operands
    // before it writes `d`: ziskemu (`opc_arith256_mod`, `opc_arith384_mod`), the assembly
    // emulator (`arith256_mod.asm`, `Arith384Mod` in lib-c) and the proof's memory trace (reads
    // at memory step 2 of the call, writes at 3, `MemBusHelpers::mem_aligned_op`).
    let mut square = ArithMod::<N> {
        a: at,
        b: at,
        c: &zero,
        module,
        d: at,
    };
    let mut multiply = ArithMod::<N> {
        a: at,
        b: base,
        c: &zero,
        module,
        d: at,
    };
    // `result` holds the base from the top set bit on.
    let mut started = false;
    for byte in exponent {
        for shift in (0..8).rev() {
            if started {
                // SAFETY: `result`, `zero` and the module live through the loop.
                unsafe { arith_mod(&mut square) };
            }
            if (byte >> shift) & 1 == 1 {
                if started {
                    // SAFETY: as above, and `base` too.
                    unsafe { arith_mod(&mut multiply) };
                }
                started = true;
            }
        }
        // Zero stays zero, and a base that shares every prime factor of the modulus reaches it
        // (an even base modulo a power of two within a few squarings). Once a byte, low limb
        // first, so the check costs about two steps per byte when the result is not zero.
        // SAFETY: `at` points to `result`, which only the syscall writes.
        if unsafe { (*at)[0] == 0 && *at == zero } {
            break;
        }
    }
    result
}

/// `base ^ exponent mod module`, with the same contract as [`power_by_bits`], by fixed windows of
/// `W` bits (2 or 4, so a byte holds whole windows) over a table of `T = 2^W` powers: from the
/// exponent's first nonzero digit, `W` squarings per digit and one product by base^digit unless
/// the digit is 0.
#[inline(always)]
fn power_by_windows<const N: usize, const W: u32, const T: usize>(
    base: &[u64; N],
    exponent: &[u8],
    module: &[u64; N],
) -> [u64; N] {
    const { assert!(T == 1 << W && 8 % W == 0) };
    let zero = [0u64; N];
    let Some((first, rest)) = exponent.split_first() else {
        return const { one::<N>() };
    };
    // base^d at entry d for d in 1..T, each but the first written in place by the syscall.
    // Nothing reads entry 0, since a zero digit multiplies by nothing, and filling the table
    // first would cost a store per limb of every entry on every call.
    let mut table = MaybeUninit::<[[u64; N]; T]>::uninit();
    let entries = table.as_mut_ptr().cast::<[u64; N]>();
    // SAFETY: T is at least 4, so entries 1 to T - 1 are inside the table; entry `digit - 1` is
    // written before entry `digit` reads it, and the two differ.
    unsafe {
        entries.add(1).write(*base);
        for digit in 2..T {
            arith_mod(&mut ArithMod::<N> {
                a: entries.add(digit - 1),
                b: base,
                c: &zero,
                module,
                d: entries.add(digit),
            });
        }
    }
    let mut result = zero;
    let at = &raw mut result;
    // Both blocks write over an operand they read, as in `power_by_bits`.
    let mut square = ArithMod::<N> {
        a: at,
        b: at,
        c: &zero,
        module,
        d: at,
    };
    let mut multiply = ArithMod::<N> {
        a: at,
        b: base,
        c: &zero,
        module,
        d: at,
    };
    // A digit is below T, so its entry is inside the table and written.
    let mask = (T - 1) as u8;
    let mut window = |digit: u8| {
        for _ in 0..W {
            // SAFETY: `result`, `zero`, the module and the table live through the loops.
            unsafe { arith_mod(&mut square) };
        }
        if digit != 0 {
            // SAFETY: as above.
            unsafe {
                multiply.b = entries.add(usize::from(digit));
                arith_mod(&mut multiply);
            }
        }
    };
    // The first byte is not zero, so `result` holds a power from its top nonzero digit on.
    let mut started = false;
    for shift in (0..8 / W).rev() {
        let digit = (first >> (shift * W)) & mask;
        if started {
            window(digit);
        } else if digit != 0 {
            // SAFETY: `at` points to `result`, and the digit's entry is written.
            unsafe { *at = *entries.add(usize::from(digit)) };
            started = true;
        }
    }
    for byte in rest {
        // As in `power_by_bits`, once a byte.
        // SAFETY: `at` points to `result`, which only the syscall writes.
        if unsafe { (*at)[0] == 0 && *at == zero } {
            break;
        }
        for shift in (0..8 / W).rev() {
            window((byte >> (shift * W)) & mask);
        }
    }
    result
}

/// `base mod module`: a base of at most `8 N` bytes already below the module as it is, one call
/// if it is not; a longer one by Horner's rule over chunks of `8 N` bytes from the most
/// significant, each chunk one call, `reduced * (2^(64 N) mod module) + chunk`.
fn reduce<const N: usize>(base: &[u8], module: &[u64; N]) -> [u64; N] {
    let zero = [0u64; N];
    if base.len() <= 8 * N {
        let value = limbs(base);
        return if below(&value, module) {
            value
        } else {
            mul_add_mod(&zero, &zero, &value, module)
        };
    }
    let weight = if base.len() > 8 * N {
        // 2^(32 N), whose square is 2^(64 N): the weight of a chunk over the next one.
        let mut half = zero;
        if let Some(limb) = half.get_mut(N / 2) {
            *limb = 1;
        }
        mul_add_mod(&half, &half, &zero, module)
    } else {
        zero
    };
    let mut reduced = zero;
    for chunk in base.rchunks(8 * N).rev() {
        reduced = mul_add_mod(&reduced, &weight, &limbs(chunk), module);
    }
    reduced
}

const fn one<const N: usize>() -> [u64; N] {
    let mut one = [0; N];
    one[0] = 1;
    one
}

/// `a < b`, from the top limb.
fn below<const N: usize>(a: &[u64; N], b: &[u64; N]) -> bool {
    for (a, b) in a.iter().zip(b).rev() {
        if a != b {
            return a < b;
        }
    }
    false
}

/// At most `8 N` big-endian bytes as little-endian limbs, a whole word at a time below the top
/// one.
fn limbs<const N: usize>(bytes: &[u8]) -> [u64; N] {
    let mut limbs = [0; N];
    let (head, words) = bytes.as_rchunks::<8>();
    for (limb, word) in limbs.iter_mut().zip(words.iter().rev()) {
        *limb = u64::from_be_bytes(*word);
    }
    if let Some(limb) = limbs.get_mut(words.len()) {
        *limb = head
            .iter()
            .fold(0, |value, byte| (value << 8) | u64::from(*byte));
    }
    limbs
}

/// `(a * b + c) mod module` for a module that is not zero.
pub(crate) fn mul_add_mod<const N: usize>(
    a: &[u64; N],
    b: &[u64; N],
    c: &[u64; N],
    module: &[u64; N],
) -> [u64; N] {
    let mut d = [0; N];
    // SAFETY: five live operands.
    unsafe {
        arith_mod(&mut ArithMod::<N> {
            a,
            b,
            c,
            module,
            d: &mut d,
        })
    };
    d
}

/// One `arith256_mod` (N = 4) or `arith384_mod` (N = 6).
///
/// # Safety
///
/// Every pointer in the block is to a live, 8-aligned operand for the call, and the module is not
/// zero.
unsafe fn arith_mod<const N: usize>(params: &mut ArithMod<N>) {
    // The casts below give the syscall a block of the width it reads.
    const { assert!(N == 4 || N == 6) };
    let params = &raw mut *params;
    // SAFETY: guaranteed by the caller, and N is the syscall's width.
    unsafe {
        if N == 4 {
            syscall::syscall_arith256_mod(params.cast());
        } else {
            syscall::syscall_arith384_mod(params.cast());
        }
    }
}

/// ziskos's C symbols, linked by `bin/zisk`, declared only for the ZisK target.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod syscall {
    unsafe extern "C" {
        pub fn syscall_arith256_mod(params: *mut super::ArithMod<4>);
        pub fn syscall_arith384_mod(params: *mut super::ArithMod<6>);
    }
}

/// What the syscalls compute, so the ZisK arm runs on the host in tests: every operand is read
/// before `d` is written, as ziskos does.
#[cfg(all(test, not(all(target_os = "zkvm", target_vendor = "zisk"))))]
mod syscall {
    use super::ArithMod;
    use crate::host::bigint;

    fn model<const N: usize>(params: *mut ArithMod<N>) {
        // SAFETY: the caller passes a block of live operands.
        let (a, b, c, module) = unsafe {
            let params = &*params;
            (*params.a, *params.b, *params.c, *params.module)
        };
        assert!(module != [0; N], "arith_mod with a zero module");
        let mut sum = bigint::mul(&a, &b);
        sum.resize(2 * N + 1, 0);
        let mut carry = 0u128;
        for (index, limb) in sum.iter_mut().enumerate() {
            let total = u128::from(*limb) + u128::from(c.get(index).copied().unwrap_or(0)) + carry;
            *limb = total as u64;
            carry = total >> 64;
        }
        let mut d = [0u64; N];
        for (out, limb) in d.iter_mut().zip(bigint::rem(&sum, &module)) {
            *out = limb;
        }
        // SAFETY: as above.
        unsafe { *(*params).d = d };
    }

    pub unsafe fn syscall_arith256_mod(params: *mut ArithMod<4>) {
        model(params);
    }

    pub unsafe fn syscall_arith384_mod(params: *mut ArithMod<6>) {
        model(params);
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

    /// `zeros` zero bytes, then `significant` bytes of a value of at least 2.
    fn padded(state: &mut u64, zeros: usize, significant: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; zeros];
        bytes.extend(random_bytes(state, significant));
        if let Some(top) = bytes.get_mut(zeros) {
            *top |= 2;
        }
        bytes
    }

    /// The result through this path, or `None` when it leaves the modulus to `modexp_long`.
    fn ours(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![0u8; modulus.len()];
        modexp(base, exponent, modulus, &mut out).then_some(out)
    }

    fn check(base: &[u8], exponent: &[u8], modulus: &[u8]) {
        let expected = bigint::modexp(base, exponent, modulus);
        let actual = ours(base, exponent, modulus).expect("a modulus of this path");
        assert_eq!(
            actual,
            expected,
            "base {} exponent {} modulus {}",
            primitives::hex::encode(base),
            primitives::hex::encode(exponent),
            primitives::hex::encode(modulus)
        );
    }

    fn be(value: &[u64]) -> Vec<u8> {
        bigint::to_be_bytes(value, value.len() * 8)
    }

    #[test]
    fn the_path_takes_every_modulus_below_2_384() {
        let two_256 = be(&[0, 0, 0, 0, 1]);
        let two_384_minus_one = be(&[u64::MAX; 6]);
        let two_384 = be(&[0, 0, 0, 0, 0, 0, 1]);
        let mut state = 0x2_u64;
        let base = random_bytes(&mut state, 64);
        let taken = [
            vec![],
            vec![0],
            vec![0; 48],
            vec![0; 1024],
            vec![1],
            vec![0, 1],
            [vec![0; 1000], vec![1]].concat(),
            vec![2],
            vec![0, 0, 3],
            vec![1, 0],
            be(&[u64::MAX; 4]),
            two_256[7..].to_vec(),
            two_256,
            two_384_minus_one.clone(),
            [vec![0; 976], two_384_minus_one].concat(),
        ];
        for modulus in taken {
            // A base above the modulus, so its reduction shows the module the syscall got.
            let mut above = be(&bigint::mul(
                &bigint::from_be_bytes(&modulus),
                &bigint::from_be_bytes(&modulus),
            ));
            above.push(0x05);
            for base in [&base[..], &above[..], &[7][..]] {
                for exponent in [&[][..], &[0][..], &[1][..], &[0x01, 0x00, 0x01][..]] {
                    check(base, exponent, &modulus);
                }
            }
        }
        for modulus in [two_384[7..].to_vec(), two_384, vec![0xff; 1024]] {
            let mut out = vec![0u8; modulus.len()];
            assert!(
                !modexp(&base, &[0x01, 0x00, 0x01], &modulus, &mut out),
                "{}",
                primitives::hex::encode(&modulus)
            );
            assert!(out.iter().all(|byte| *byte == 0));
        }
    }

    #[test]
    fn edge_cases_match_the_host_arm() {
        let mut state = 0x6a_u64;
        // Powers of two, where an even base reaches zero, as moduli.
        let mut moduli = vec![
            vec![2],
            vec![3],
            vec![0xff],
            vec![0x01, 0x00],
            be(&[0, 1]),
            be(&[0, 0, 0, 1 << 63]),
            be(&[0, 0, 0, 0, 1]),
            be(&[0, 0, 0, 0, 0, 1]),
        ];
        for significant in [8, 31, 32, 33, 39, 47, 48] {
            let mut modulus = padded(&mut state, 0, significant);
            if let Some(low) = modulus.last_mut() {
                *low = 0x55;
            }
            moduli.push(modulus);
        }
        let exponents: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0; 40],
            vec![1],
            vec![0, 0, 1],
            vec![2],
            vec![0x80],
            vec![0x01, 0xff, 0xff, 0xff],
            vec![0xff; 33],
            vec![0x03, 0x01],
            vec![0x02, 0x00, 0x05],
            [vec![0; 1000], vec![0x03]].concat(),
        ];
        for modulus in moduli {
            // One off the modulus, when its low limb is neither 0 nor u64::MAX.
            let value = bigint::from_be_bytes(&modulus);
            let mut below = value.clone();
            below[0] = below[0].wrapping_sub(1);
            let mut above = value.clone();
            above[0] = above[0].wrapping_add(1);
            let bases: Vec<Vec<u8>> = vec![
                vec![],
                vec![0],
                vec![0; 100],
                vec![1],
                vec![2],
                vec![6],
                be(&[0, 1]),
                modulus.clone(),
                be(&below),
                be(&above),
                be(&bigint::mul(&value, &[2])),
                be(&bigint::mul(&value, &value)),
                [vec![0; 60], modulus.clone()].concat(),
                random_bytes(&mut state, 1024),
            ];
            for modulus in [modulus.clone(), [vec![0; 9], modulus].concat()] {
                for base in &bases {
                    for exponent in &exponents {
                        check(base, exponent, &modulus);
                    }
                }
            }
        }
        // A 40-byte base, the exponent 0x01FFFFFF and a 39-byte modulus.
        let base = random_bytes(&mut state, 40);
        let modulus = padded(&mut state, 0, 39);
        check(&base, &[0x01, 0xff, 0xff, 0xff], &modulus);
    }

    #[test]
    fn a_power_that_reaches_zero_stays_zero() {
        // 2^64 cubed is 2^192 modulo 2^320: a low limb of zero on a result that is not zero,
        // after the first byte. The second byte takes it to zero.
        let modulus = be(&[0, 0, 0, 0, 0, 1]);
        assert_eq!(
            ours(&be(&[0, 1]), &[0x03, 0x01], &modulus),
            Some(vec![0; 48])
        );
        let mut expected = vec![0; 48];
        expected[23] = 1;
        assert_eq!(ours(&be(&[0, 1]), &[0x03], &modulus), Some(expected));
        // 2^512 modulo 2^256 is zero after the first byte; the rest keeps it there.
        let modulus = be(&[0, 0, 0, 0, 1]);
        assert_eq!(ours(&[2], &[0x02, 0x00, 0xff], &modulus), Some(vec![0; 40]));
        // An odd base never reaches zero modulo a power of two.
        check(&[3], &[0x02, 0x00, 0xff], &modulus);
    }

    #[test]
    fn the_output_is_left_padded_to_the_modulus_length() {
        let mut state = 0x9_u64;
        let modulus = padded(&mut state, 976, 33);
        let out = ours(&[3], &[5], &modulus).expect("a 33-byte modulus");
        assert_eq!(out.len(), 1009);
        assert!(out[..976].iter().all(|byte| *byte == 0));
        assert_eq!(out, bigint::modexp(&[3], &[5], &modulus));
        let modulus = padded(&mut state, 1023, 1);
        let out = ours(&[3], &[5], &modulus).expect("a one-byte modulus");
        assert_eq!(out.len(), 1024);
        assert!(out[..1023].iter().all(|byte| *byte == 0));
        assert_eq!(out, bigint::modexp(&[3], &[5], &modulus));
        // A modulus of exactly 48 bytes fills the whole output.
        let modulus = padded(&mut state, 0, 48);
        let base = random_bytes(&mut state, 48);
        assert_eq!(
            ours(&base, &[0x01, 0x00, 0x01], &modulus),
            Some(bigint::modexp(&base, &[0x01, 0x00, 0x01], &modulus))
        );
    }

    /// The base's reduction is skipped only for a base of at most `8 N` bytes already below the
    /// modulus. At every modulus length, with and without leading zero bytes: a base equal to
    /// the modulus, one above and one below it, all ones at the modulus's length and at `8 N`
    /// bytes, zero, and the modulus behind zero bytes one past `8 N` (Horner's rule).
    #[test]
    fn a_base_is_reduced_unless_already_below_the_modulus() {
        let mut state = 0x77_u64;
        for length in 1..=LIMBS_BYTES {
            let mut modulus = padded(&mut state, 0, length);
            if let Some(low) = modulus.last_mut() {
                *low = 0x55;
            }
            let width = if length <= SHORT_BYTES {
                SHORT_BYTES
            } else {
                LIMBS_BYTES
            };
            let mut above = modulus.clone();
            let mut below = modulus.clone();
            if let (Some(up), Some(down)) = (above.last_mut(), below.last_mut()) {
                *up += 1;
                *down -= 1;
            }
            let bases = [
                modulus.clone(),
                above,
                below,
                vec![0xff; length],
                vec![0xff; width],
                vec![0; width],
                [vec![0; width + 1 - length], modulus.clone()].concat(),
                random_bytes(&mut state, width),
            ];
            let mut exponents = vec![vec![], vec![0], vec![1], vec![3], vec![0x01, 0x00, 0x01]];
            exponents.extend(exponents_of(&mut state, 85));
            for modulus in [modulus.clone(), [vec![0; 3], modulus].concat()] {
                for base in &bases {
                    for exponent in &exponents {
                        check(base, exponent, &modulus);
                    }
                }
            }
        }
    }

    #[test]
    fn both_arms_agree_on_random_operands_around_every_boundary() {
        let mut state = 0x384_u64;
        let base_lengths = [0, 1, 8, 31, 32, 33, 47, 48, 49, 95, 96, 97, 145, 1024];
        let exponent_lengths = [0, 1, 2, 4, 8, 32, 33, 64];
        for case in 0..20_000usize {
            let significant = 1 + case % LIMBS_BYTES;
            let zeros = [0, 0, 1, 15, 976][next(&mut state) as usize % 5];
            let modulus = padded(&mut state, zeros, significant);
            let base_length = base_lengths[next(&mut state) as usize % base_lengths.len()];
            let base = match next(&mut state) % 8 {
                // A multiple of the modulus, zero included.
                0 => bigint::to_be_bytes(
                    &bigint::mul(&bigint::from_be_bytes(&modulus), &[next(&mut state) % 4]),
                    LIMBS_BYTES + 8,
                ),
                _ => random_bytes(&mut state, base_length),
            };
            let exponent_length =
                exponent_lengths[next(&mut state) as usize % exponent_lengths.len()];
            let mut exponent = random_bytes(&mut state, exponent_length);
            if let Some(top) = exponent.first_mut()
                && next(&mut state).is_multiple_of(3)
            {
                *top = 0;
            }
            check(&base, &exponent, &modulus);
        }
    }

    /// Exponents of exactly `bits` bits (at least one): all ones, random, the top bit alone, and
    /// the top and bottom bits.
    fn exponents_of(state: &mut u64, bits: usize) -> [Vec<u8>; 4] {
        let length = bits.div_ceil(8);
        let top = 1u8 << ((bits - 1) % 8);
        let shape = |mut bytes: Vec<u8>| {
            bytes[0] = (bytes[0] & (top - 1)) | top;
            bytes
        };
        let all_ones = shape(vec![0xff; length]);
        let random = shape(random_bytes(state, length));
        let mut alone = vec![0; length];
        alone[0] = top;
        let mut ends = alone.clone();
        *ends.last_mut().unwrap() |= 1;
        [all_ones, random, alone, ends]
    }

    #[test]
    fn every_window_width_matches_the_host_arm_around_its_bit_lengths() {
        let mut state = 0x77_u64;
        // Each side of 16 and 85 bits, whole and partial first bytes, and EIP-7823's longest.
        let bit_lengths = [1, 7, 8, 9, 15, 16, 17, 24, 25, 84, 85, 86, 257, 1023, 8192];
        let mut moduli = Vec::new();
        // Each side of the 32 bytes that move a modulus from four limbs to six.
        for significant in [1, 8, 31, 32, 33, 47, 48] {
            let mut odd = padded(&mut state, 0, significant);
            *odd.last_mut().unwrap() |= 1;
            let mut even = padded(&mut state, 0, significant);
            *even.last_mut().unwrap() &= !1;
            let mut power_of_two = vec![0; significant];
            power_of_two[0] = 0x80;
            for modulus in [odd, even, power_of_two] {
                moduli.push([vec![0; 3], modulus.clone()].concat());
                moduli.push(modulus);
            }
        }
        for bits in bit_lengths {
            for exponent in exponents_of(&mut state, bits) {
                for modulus in &moduli {
                    // A base above every modulus, and an even one that reaches zero modulo a
                    // power of two.
                    let base = random_bytes(&mut state, 64);
                    check(&base, &exponent, modulus);
                    check(&[6], &exponent, modulus);
                }
            }
        }
    }

    /// The windowed powers against the binary one and the host arm, on every exponent length the
    /// table and digit loops can see, whichever width `modular_power` would pick for it.
    fn windows_agree_with_bits<const N: usize>(state: &mut u64) {
        // First bytes whose top nonzero digit sits at each place of a 2- and a 4-bit window.
        let firsts = [
            0x01, 0x02, 0x03, 0x04, 0x0c, 0x0f, 0x10, 0x30, 0x40, 0x80, 0xff,
        ];
        let lengths = [1, 2, 3, 4, 5, 8, 11, 12, 33, 64];
        for case in 0..3_000usize {
            let modulus = padded(state, 0, 1 + case % (8 * N));
            let module = limbs::<N>(&modulus);
            let base = reduce(&random_bytes(state, 8 * N + 8), &module);
            let mut exponent = random_bytes(state, lengths[case % lengths.len()]);
            exponent[0] = firsts[next(state) as usize % firsts.len()];
            let expected = power_by_bits(&base, &exponent, &module);
            let oracle = bigint::modexp(&be(&base), &exponent, &modulus);
            assert_eq!(expected, limbs::<N>(&oracle));
            assert_eq!(
                power_by_windows::<N, 2, 4>(&base, &exponent, &module),
                expected
            );
            assert_eq!(
                power_by_windows::<N, 4, 16>(&base, &exponent, &module),
                expected
            );
        }
    }

    #[test]
    fn windows_agree_with_bits_on_both_syscalls() {
        let mut state = 0x24_u64;
        windows_agree_with_bits::<4>(&mut state);
        windows_agree_with_bits::<6>(&mut state);
    }

    #[test]
    fn a_power_that_reaches_zero_stays_zero_in_windows() {
        // 2^64 modulo 2^320: a low limb of zero on a power that is not zero, after the first
        // byte (2^192 from the digit 3), then zero from the next byte on.
        let module = limbs::<6>(&be(&[0, 0, 0, 0, 0, 1]));
        let base = limbs::<6>(&be(&[0, 1]));
        let mut expected = [0; 6];
        expected[3] = 1;
        assert_eq!(
            power_by_windows::<6, 2, 4>(&base, &[0x03], &module),
            expected
        );
        assert_eq!(
            power_by_windows::<6, 4, 16>(&base, &[0x03], &module),
            expected
        );
        for exponent in [[0x03, 0x01], [0x01, 0x00]] {
            assert_eq!(
                power_by_windows::<6, 2, 4>(&base, &exponent, &module),
                [0; 6]
            );
            assert_eq!(
                power_by_windows::<6, 4, 16>(&base, &exponent, &module),
                [0; 6]
            );
        }
        // Through `modexp`, on both widths: an even base modulo a power of two with exponents in
        // 2- and 4-bit windows reaches zero; an odd one never does.
        let mut state = 0x0_u64;
        for modulus in [be(&[0, 0, 0, 1 << 63]), be(&[0, 0, 0, 0, 0, 1])] {
            for bits in [16, 40, 85, 300] {
                for exponent in exponents_of(&mut state, bits) {
                    assert_eq!(
                        ours(&[2], &exponent, &modulus),
                        Some(vec![0; modulus.len()])
                    );
                    check(&[3], &exponent, &modulus);
                    check(&be(&[0, 1]), &exponent, &modulus);
                }
            }
        }
    }
}
