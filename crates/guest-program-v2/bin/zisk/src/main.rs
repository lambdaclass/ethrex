//! The ZisK guest: reads the stateless input and writes the 43-byte output.
#![no_main]

use std::io::Write;

ziskos::entrypoint!(main);

fn main() {
    #[cfg(feature = "profiling")]
    crypto::profile::calibrate();
    install_halting_panic_hook();
    let input = read_input();
    if cfg!(feature = "panic-test") {
        panic!(
            "panic-test: deliberate panic on a {}-byte input",
            input.len()
        );
    }
    write_output(&run(input));
    #[cfg(feature = "profiling")]
    crypto::profile::report_resumes();
}

#[cfg(any(
    all(feature = "crypto-test", feature = "keccak-bench"),
    all(feature = "crypto-test", feature = "evm-test"),
    all(feature = "crypto-test", feature = "payload-test"),
    all(feature = "crypto-test", feature = "heap-test"),
    all(feature = "keccak-bench", feature = "evm-test"),
    all(feature = "keccak-bench", feature = "payload-test"),
    all(feature = "keccak-bench", feature = "heap-test"),
    all(feature = "evm-test", feature = "payload-test"),
    all(feature = "evm-test", feature = "heap-test"),
    all(feature = "payload-test", feature = "heap-test"),
))]
compile_error!(
    "crypto-test, keccak-bench, evm-test, payload-test and heap-test are separate guests; \
     enable one"
);

/// The stateless guest: the 43-byte `StatelessValidationResult` of the input.
#[cfg(not(any(
    feature = "crypto-test",
    feature = "keccak-bench",
    feature = "evm-test",
    feature = "payload-test",
    feature = "heap-test"
)))]
fn run(input: &[u8]) -> [u8; 43] {
    stateless::run(input, &crypto::ZiskCrypto::new())
}

/// One primitive call in `crypto::ops`'s format, through the ZisK arm.
#[cfg(all(
    feature = "crypto-test",
    not(any(
        feature = "keccak-bench",
        feature = "evm-test",
        feature = "payload-test",
        feature = "heap-test"
    ))
))]
fn run(input: &[u8]) -> Vec<u8> {
    crypto::ops::run(&crypto::ZiskCrypto::new(), input)
}

/// One state test or bare frame, through `evm::test_vector`, the same code the host runs, so the
/// output can be compared with the host's byte for byte.
#[cfg(all(
    feature = "evm-test",
    not(any(
        feature = "crypto-test",
        feature = "keccak-bench",
        feature = "payload-test",
        feature = "heap-test"
    ))
))]
fn run(input: &[u8]) -> Vec<u8> {
    evm::test_vector::run(input, &crypto::ZiskCrypto::new()).encode()
}

/// A full 0x1401 input's root and block-hash verdict, through `stateless::check_payload`, the
/// same code the host runs, so the output can be compared with the host's byte for byte.
#[cfg(all(
    feature = "payload-test",
    not(any(
        feature = "crypto-test",
        feature = "keccak-bench",
        feature = "evm-test",
        feature = "heap-test"
    ))
))]
fn run(input: &[u8]) -> [u8; stateless::payload_check::CHECK_SIZE] {
    stateless::check_payload(input, &crypto::ZiskCrypto::new())
}

/// keccak256 of every message in `input` (each a u16 little-endian length and its bytes);
/// the output is the four little-endian word sums of all hashes, which a repeated message
/// does not cancel.
#[cfg(all(
    feature = "keccak-bench",
    not(any(
        feature = "crypto-test",
        feature = "evm-test",
        feature = "payload-test",
        feature = "heap-test"
    ))
))]
fn run(input: &[u8]) -> Vec<u8> {
    use crypto::Crypto;
    let crypto = crypto::ZiskCrypto::new();
    let mut sums = [0u64; 4];
    let mut rest = input;
    while let Some((length, tail)) = rest.split_first_chunk::<2>() {
        let Some((message, tail)) = tail.split_at_checked(usize::from(u16::from_le_bytes(*length)))
        else {
            break;
        };
        let hash = crypto.keccak256(message);
        for (sum, word) in sums.iter_mut().zip(hash.0.as_chunks::<8>().0) {
            *sum = sum.wrapping_add(u64::from_le_bytes(*word));
        }
        rest = tail;
    }
    sums.iter().flat_map(|sum| sum.to_le_bytes()).collect()
}

/// The heap's checks (feature `heap-test`), one case a run, its first input byte:
///
/// - 0, `heap-ok`: allocates 64 MiB, writes a non-zero pattern over it and releases it, checks
///   that a zeroed allocation in the released range reads zero, then makes two MODEXP calls on
///   `crypto`'s long path (the rest of the input: twice a 64-byte base, a 32-byte exponent, a
///   64-byte modulus and the 64-byte result), the second in the scratch the first allocated,
///   checks each result and the first one again after the second call, and writes
///   `heap-ok\0`. ziskemu's `RAM USAGE` must still report the 64 MiB.
/// - 1, 2, 3 (`oom-alloc`, `oom-zeroed`, `oom-realloc`): asks `alloc`, `alloc_zeroed` or
///   `realloc` for 1 GiB, more than the heap, which must end in the out-of-memory halt.
///
/// Any other input, or a failed check, panics, which halts before any output.
#[cfg(all(
    feature = "heap-test",
    not(any(
        feature = "crypto-test",
        feature = "keccak-bench",
        feature = "evm-test",
        feature = "payload-test"
    ))
))]
fn run(input: &[u8]) -> [u8; 8] {
    use std::alloc::{Layout, alloc, alloc_zeroed, realloc};

    const PAST_THE_HEAP: usize = 1 << 30;
    let Some((&case, calls)) = input.split_first() else {
        panic!("heap-test: an empty input");
    };
    // SAFETY: each layout has a non-zero size; a pointer is never used past its allocation.
    unsafe {
        let small = Layout::from_size_align(64, 8).unwrap_or(Layout::new::<u64>());
        let large = Layout::from_size_align(PAST_THE_HEAP, 8).unwrap_or(small);
        // Kept from the optimizer, which may drop an allocation nothing reads.
        let past = match case {
            0 => core::ptr::null_mut(),
            1 => alloc(large),
            2 => alloc_zeroed(large),
            3 => realloc(alloc(small), small, PAST_THE_HEAP),
            _ => panic!("heap-test: no case {case}"),
        };
        std::hint::black_box(past);
    }
    if case != 0 {
        panic!("heap-test: case {case} allocated past the heap");
    }
    // Opaque to the optimizer, which may drop memory nothing reads or assume a zeroed
    // allocation reads zero.
    let mark = heap::mark();
    let mut pattern = vec![0u8; 64 << 20];
    pattern.fill(0xa5);
    std::hint::black_box(&mut pattern);
    drop(pattern);
    // SAFETY: `pattern`, the only allocation since the mark, is dropped.
    unsafe { heap::release(mark) };
    let zeroed = std::hint::black_box(vec![0u64; 8 << 20]);
    assert!(
        zeroed.iter().all(|word| *word == 0),
        "released memory reads dirty"
    );
    drop(zeroed);
    const CALL: usize = 64 + 32 + 64 + 64;
    let (first, second) = calls.split_at_checked(CALL).unwrap_or_default();
    assert_eq!(
        second.len(),
        CALL,
        "heap-test: two MODEXP calls of {CALL} bytes"
    );
    let crypto = crypto::ZiskCrypto::new();
    let modexp = |call: &[u8]| {
        use crypto::Crypto;
        let (base, rest) = call.split_at(64);
        let (exponent, rest) = rest.split_at(32);
        let (modulus, expected) = rest.split_at(64);
        let mut result = vec![0u8; modulus.len()];
        assert!(
            crypto.modexp(base, exponent, modulus, &mut result),
            "MODEXP refused its operands"
        );
        assert_eq!(result, expected, "MODEXP's result");
        result
    };
    let kept = modexp(first);
    modexp(second);
    assert_eq!(kept, first[160..], "the first result after the second call");
    *b"heap-ok\0"
}

/// The input through the zkvm-standards IO ABI that ziskos exports: zero-copy, 8-aligned,
/// in the read-only input region.
fn read_input() -> &'static [u8] {
    crypto::profile_scope!(Platform);
    let mut data: *const u8 = std::ptr::null();
    let mut len: usize = 0;
    // SAFETY: both out-pointers are valid for writes.
    unsafe { zkvm_interface::read_input(&mut data, &mut len) };
    if data.is_null() {
        return &[];
    }
    // SAFETY: ziskos reports `len` readable bytes at `data`, in a region that is never
    // written and lives for the whole run.
    unsafe { std::slice::from_raw_parts(data, len) }
}

fn write_output(output: &[u8]) {
    crypto::profile_scope!(SchemaOutput);
    // SAFETY: `output` is readable for `output.len()` bytes.
    unsafe { zkvm_interface::write_output(output.as_ptr(), output.len()) };
}

/// A panic must end the run with no output. ZisK's default panic path ends in `unimp`, which
/// the transpiler does not treat as a halt, so execution could fall through into whatever code
/// follows. The exit code is not proven either, so only a halt makes the run unprovable.
fn install_halting_panic_hook() {
    crypto::profile_scope!(Platform);
    std::panic::set_hook(Box::new(|info| {
        // A failed print must not panic again: a nested panic aborts without the halt.
        let _ = writeln!(std::io::stderr(), "{info}");
        halt();
    }));
}

#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
fn halt() -> ! {
    // SAFETY: 0xFFFFFFFF is transpiled to ZisK's halt operation, which ends the run with an
    // error ("finished with error") and never returns.
    unsafe { std::arch::asm!(".word 0xFFFFFFFF", options(noreturn)) }
}

#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
fn halt() -> ! {
    std::process::abort()
}

/// The global allocator (ziskos's `zisk-custom-alloc`): a bump allocator over ziskos's heap,
/// whose cursor the `heap-test` guest takes back to a mark to check that released memory reads
/// zero when it is zeroed again; no other guest releases. `ZISK_BUMP_HEAP_POS` always holds the
/// highest address handed out, which ziskemu reports as `RAM USAGE` when the run ends, so a
/// release never hides the peak. Every entry point ends in the out-of-memory panic when the
/// heap is spent, never in a null, which `handle_alloc_error` would turn into an abort past
/// the halting hook.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod heap {
    use std::alloc::{GlobalAlloc, Layout};

    use primitives::heap::{bump, dirty};

    unsafe extern "C" {
        /// ziskos's bump position, set to the heap's bottom before `main`: here the highest
        /// address the allocator ever handed out.
        static mut ZISK_BUMP_HEAP_POS: usize;
        static mut ZISK_BUMP_HEAP_TOP: usize;
    }

    /// The next free address, or 0 before the first allocation, which starts at the bottom.
    static mut CURSOR: usize = 0;

    struct Heap;

    #[global_allocator]
    static HEAP: Heap = Heap;

    #[cold]
    #[inline(never)]
    fn out_of_memory() -> ! {
        panic!("OOM limit of heap")
    }

    /// Hands out a block for `layout` and returns it with the high-water mark before it.
    ///
    /// # Safety
    ///
    /// Single-threaded: nothing else touches the cursor or the mark meanwhile.
    unsafe fn take(layout: Layout) -> (*mut u8, usize) {
        // SAFETY: single-threaded, as the caller guarantees.
        unsafe {
            let high = ZISK_BUMP_HEAP_POS;
            let cursor = if CURSOR == 0 { high } else { CURSOR };
            let Some((start, end)) =
                bump(cursor, layout.size(), layout.align(), ZISK_BUMP_HEAP_TOP)
            else {
                out_of_memory()
            };
            CURSOR = end;
            if end > high {
                ZISK_BUMP_HEAP_POS = end;
            }
            (start as *mut u8, high)
        }
    }

    // SAFETY: every block is fresh or past a release, aligned as asked, and never handed out
    // twice while live: only memory allocated after a mark is released, by callers that keep
    // nothing of it.
    unsafe impl GlobalAlloc for Heap {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the guest is single-threaded.
            unsafe { take(layout).0 }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the guest is single-threaded; the block is writable for its size.
            unsafe {
                let (block, high) = take(layout);
                let reused = dirty(block as usize, layout.size(), high);
                if reused > 0 {
                    ziskos::ziskos_memset!(ptr: block, 0, reused);
                }
                block
            }
        }

        unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}

        unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: the guest is single-threaded; `new_size` with the old alignment is a
            // valid layout by `realloc`'s contract, and the two blocks do not overlap.
            unsafe {
                let (moved, _) = take(Layout::from_size_align_unchecked(new_size, layout.align()));
                ziskos::ziskos_memcpy!(ptr: moved, block, layout.size().min(new_size));
                moved
            }
        }
    }

    /// The cursor, which [`release`] takes back to.
    #[cfg(feature = "heap-test")]
    pub fn mark() -> usize {
        // SAFETY: the guest is single-threaded.
        unsafe {
            if CURSOR == 0 {
                ZISK_BUMP_HEAP_POS
            } else {
                CURSOR
            }
        }
    }

    /// Takes the cursor back to `mark`: everything allocated since is free again.
    ///
    /// # Safety
    ///
    /// `mark` is a [`mark`] taken before, and nothing allocated since it is used again: the
    /// next allocations hand that memory out anew.
    #[cfg(feature = "heap-test")]
    pub unsafe fn release(mark: usize) {
        // SAFETY: the guest is single-threaded.
        unsafe {
            if mark <= CURSOR {
                CURSOR = mark;
            }
        }
    }
}

/// C symbols the library crates declare under the ZisK cfg for ziskos items that are not C
/// symbols themselves, so the library crates never link ziskos.
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
mod guest_symbols {
    /// Writes the JUMPDEST bitmap of `bytecode` through ZisK's jump_dest syscall and returns
    /// true, or returns false without calling it when a buffer is not 8-aligned: the emulator
    /// only debug-asserts the alignment, so a misaligned call runs under ziskemu and then
    /// cannot be proved. A `size` of 0 writes nothing.
    ///
    /// # Safety
    ///
    /// `bitmap` is writable for `size.div_ceil(64)` words (the last one is written in full)
    /// and `bytecode` is readable for `size` bytes rounded up to a multiple of 8 (the syscall
    /// reads whole words).
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_jump_dest(
        bitmap: *mut u64,
        bytecode: *const u8,
        size: usize,
    ) -> bool {
        if !bitmap.is_aligned() || !bytecode.cast::<u64>().is_aligned() {
            return false;
        }
        ziskos::ziskos_jump_dest!(ptr: bitmap, bytecode, size);
        true
    }

    /// ziskos's division hint (`fcall_bigint_div`, the one `zkvm_modexp` uses): `a = q·b + r`
    /// as the executor computes it, unchecked, q and r written as little-endian limbs and their
    /// lengths to `lengths[0]` and `lengths[1]`. ziskos halts when a length is past its buffer;
    /// `crypto`'s long MODEXP path checks everything else before using either.
    ///
    /// # Safety
    ///
    /// `a` is readable for `a_len` limbs and `b` for `b_len`, `quotient` is writable for
    /// `quotient_len` and `remainder` for `remainder_len`, and `lengths` for two.
    #[allow(clippy::too_many_arguments)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_bigint_div(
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
        // SAFETY: guaranteed by the caller.
        let (found_quotient, found_remainder) = unsafe {
            ziskos::zisklib::fcall_bigint_div(
                core::slice::from_raw_parts(a, a_len),
                core::slice::from_raw_parts(b, b_len),
                core::slice::from_raw_parts_mut(quotient, quotient_len),
                core::slice::from_raw_parts_mut(remainder, remainder_len),
            )
        };
        // SAFETY: as above.
        unsafe {
            *lengths = found_quotient;
            *lengths.add(1) = found_remainder;
        }
    }

    /// ziskos's BN254 Fp2 inverse hint (`fcall_bn254_fp2_inv`, the one its own pairing uses):
    /// the executor's inverse of the 8 limbs at `a`, written to `inverse` unchecked; `crypto`'s
    /// pairing checks a·a⁻¹ = 1 before using it.
    ///
    /// # Safety
    ///
    /// `a` is readable and `inverse` writable for 8 limbs, and `a` is not zero, ziskos's
    /// precondition.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_bn254_fp2_inverse(a: *const u64, inverse: *mut u64) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            *inverse.cast::<[u64; 8]>() =
                ziskos::zisklib::fcall_bn254_fp2_inv(&*a.cast::<[u64; 8]>());
        }
    }

    /// ziskos's BLS12-381 Fp2 inverse hint (`fcall_bls12_381_fp2_inv`, the one its own pairing
    /// uses): the executor's inverse of the 12 limbs at `a`, written to `inverse` unchecked;
    /// `crypto`'s tower checks a·a⁻¹ = 1 before using it.
    ///
    /// # Safety
    ///
    /// `a` is readable and `inverse` writable for 12 limbs, and `a` is not zero, ziskos's
    /// precondition.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_bls12_381_fp2_inverse(a: *const u64, inverse: *mut u64) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            *inverse.cast::<[u64; 12]>() =
                ziskos::zisklib::fcall_bls12_381_fp2_inv(&*a.cast::<[u64; 12]>());
        }
    }

    /// ziskos's BLS12-381 Fp square root hint (`fcall_bls12_381_fp_sqrt`, the one its own map
    /// to G1 uses): 7 limbs to `out`, 1 and √a or 0 and √(2a), unchecked; `crypto`'s map checks
    /// the root before using it.
    ///
    /// # Safety
    ///
    /// `a` is readable for 6 limbs and `out` writable for 7.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_bls12_381_fp_sqrt(a: *const u64, out: *mut u64) {
        // ziskos hands the element to the fcall as 8 words, two past its 6 limbs: from a padded
        // copy, those reads stay inside this frame rather than past the caller's array.
        let mut padded = [0u64; 8];
        // SAFETY: guaranteed by the caller; `padded` outlives the call.
        unsafe {
            padded[..6].copy_from_slice(&*a.cast::<[u64; 6]>());
            *out.cast::<[u64; 7]>() =
                ziskos::zisklib::fcall_bls12_381_fp_sqrt(&*padded.as_ptr().cast::<[u64; 6]>());
        }
    }

    /// ziskos's chained BLAKE2b rounds (`syscalls::syscall_blake2b_rounds_chain`, the one its own
    /// `blake2b_compress` uses): `rounds` rounds over `state` with the message `input`, round `r`
    /// taking permutation `r mod 10`.
    ///
    /// # Safety
    ///
    /// `state` is writable and `input` readable for 16 limbs, both 8-aligned.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_blake2b_rounds_chain(
        rounds: u32,
        state: *mut [u64; 16],
        input: *const [u64; 16],
    ) {
        // SAFETY: guaranteed by the caller.
        unsafe { ziskos::syscalls::syscall_blake2b_rounds_chain(rounds, &mut *state, &*input) };
    }

    /// ziskos's BLS12-381 Fp2 square root hint (`fcall_bls12_381_fp2_sqrt`, the one its own map
    /// to G2 uses): 13 limbs to `out`, 1 and √a or 0 and √(a·ξ), unchecked; `crypto`'s map checks
    /// the root before using it.
    ///
    /// # Safety
    ///
    /// `a` is readable for 12 limbs and `out` writable for 13.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_bls12_381_fp2_sqrt(a: *const u64, out: *mut u64) {
        // ziskos hands the element to the fcall as 16 words, four past its 12 limbs: from a
        // padded copy, those reads stay inside this frame rather than past the caller's array.
        let mut padded = [0u64; 16];
        // SAFETY: guaranteed by the caller; `padded` outlives the call.
        unsafe {
            padded[..12].copy_from_slice(&*a.cast::<[u64; 12]>());
            *out.cast::<[u64; 13]>() =
                ziskos::zisklib::fcall_bls12_381_fp2_sqrt(&*padded.as_ptr().cast::<[u64; 12]>());
        }
    }

    /// ziskos's secp256k1 GLV hint (`fcall_secp256k1_glv_decompose`, the one its own recovery
    /// uses): 10 limbs to `out`, `k1 ‖ k2 ‖ sign1 ‖ sign2` with `±k1 ± k2·λ ≡ k (mod n)`,
    /// unchecked; `crypto`'s recovery checks the bounds, the signs and the relation before
    /// using it.
    ///
    /// # Safety
    ///
    /// `k` is readable for 4 limbs and `out` writable for 10.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_secp256k1_glv_hint(k: *const u64, out: *mut u64) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            *out.cast::<[u64; 10]>() =
                ziskos::zisklib::fcall_secp256k1_glv_decompose(&*k.cast::<[u64; 4]>());
        }
    }

    /// Asks the executor to cache the input state of the next Keccak-f permutation under
    /// `index`.
    #[unsafe(no_mangle)]
    pub extern "C" fn guest_zisk_keccakf_cache_set_index(index: u64) {
        ziskos::zisklib::fcall_set_keccakf_cache_index(index);
    }

    /// Opens the report tag whose name is at `name` (ziskos's `profile_report_start!`, which
    /// takes an identifier where the library crates hold names): the emulator aggregates
    /// every cost between it and the matching end under that name in its `-X` report.
    ///
    /// # Safety
    ///
    /// `name` points to a `&str`'s pointer and length, readable while the marker runs.
    #[cfg(feature = "profiling")]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_profile_start(name: *const [usize; 2]) {
        ziskos::ziskos_syscall!(
            ziskos::SYSCALL_PROFILE_ID,
            ziskos::PROFILE_REPORT_START_COST_ID,
            name as usize
        );
    }

    /// Closes the report tag whose name is at `name` (`profile_report_end!`).
    ///
    /// # Safety
    ///
    /// As for [`guest_zisk_profile_start`].
    #[cfg(feature = "profiling")]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_profile_end(name: *const [usize; 2]) {
        ziskos::ziskos_syscall!(
            ziskos::SYSCALL_PROFILE_ID,
            ziskos::PROFILE_REPORT_END_COST_ID,
            name as usize
        );
    }

    /// Closes the report tag at `end` and opens the one at `start` in consecutive steps: one
    /// step between two separate markers would count in neither tag, and tags change at
    /// every scope.
    ///
    /// # Safety
    ///
    /// As for [`guest_zisk_profile_start`], for both names.
    #[cfg(feature = "profiling")]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_profile_switch(
        end: *const [usize; 2],
        start: *const [usize; 2],
    ) {
        // SAFETY: two profile markers, each the `csrs`/`addi` pair the transpiler turns into
        // one profile operation; they read the names and change nothing else.
        unsafe {
            core::arch::asm!(
                "csrs {port}, {end}",
                "addi x0, x0, {end_id}",
                "csrs {port}, {start}",
                "addi x0, x0, {start_id}",
                port = const ziskos::SYSCALL_PROFILE_ID,
                end = in(reg) end,
                start = in(reg) start,
                end_id = const ziskos::PROFILE_REPORT_END_COST_ID,
                start_id = const ziskos::PROFILE_REPORT_START_COST_ID,
                options(nostack)
            );
        }
    }

    /// ZisK's own `zkvm_bls12_g1_msm`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/bls12_381.zisk`) rather than ziskos's Rust export of that name: the
    /// transpiler replaces the `csrs` with a tail jump into the routine, which returns to the
    /// caller. The routine checks each point's field, curve and subgroup membership and makes no
    /// fcall.
    ///
    /// # Safety
    ///
    /// `pairs` is readable for `num_pairs` pairs and `result` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_bls12_g1_msm(
        pairs: *const zkvm_interface::zkvm_bls12_381_g1_msm_pair,
        num_pairs: usize,
        result: *mut zkvm_interface::zkvm_bls12_381_g1_point,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_bls12_g1_msm"),
        )
    }

    /// ZisK's own `zkvm_bls12_g1_add`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/bls12_381.zisk`) rather than ziskos's Rust export of that name: the
    /// transpiler replaces the `csrs` with a tail jump into the routine, which returns to the
    /// caller. The routine checks each point's field and curve membership and makes no fcall.
    ///
    /// # Safety
    ///
    /// `p1` and `p2` are readable and `result` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_bls12_g1_add(
        p1: *const zkvm_interface::zkvm_bls12_381_g1_point,
        p2: *const zkvm_interface::zkvm_bls12_381_g1_point,
        result: *mut zkvm_interface::zkvm_bls12_381_g1_point,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_bls12_g1_add"),
        )
    }

    /// ZisK's own `zkvm_bn254_g1_mul`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/bn254.zisk`): the transpiler replaces the `csrs` with a tail jump
    /// into the routine, which returns to the caller. The routine checks the point's field and
    /// curve membership, reduces the scalar modulo the group order, and makes no fcall.
    ///
    /// # Safety
    ///
    /// `point` and `scalar` are readable and `result` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_bn254_g1_mul(
        point: *const zkvm_interface::zkvm_bn254_g1_point,
        scalar: *const zkvm_interface::zkvm_bn254_scalar,
        result: *mut zkvm_interface::zkvm_bn254_g1_point,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_bn254_g1_mul"),
        )
    }

    /// ZisK's own `zkvm_bn254_g1_add`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/bn254.zisk`): the transpiler replaces the `csrs` with a tail jump
    /// into the routine, which returns to the caller. The routine checks each point's field and
    /// curve membership and makes no fcall.
    ///
    /// # Safety
    ///
    /// `p1` and `p2` are readable and `result` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_bn254_g1_add(
        p1: *const zkvm_interface::zkvm_bn254_g1_point,
        p2: *const zkvm_interface::zkvm_bn254_g1_point,
        result: *mut zkvm_interface::zkvm_bn254_g1_point,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_bn254_g1_add"),
        )
    }

    /// ZisK's own `zkvm_keccak256`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/keccak.zisk`) rather than ziskos's Rust export of that name: the
    /// transpiler replaces the `csrs` with a tail jump into the routine, which returns to the
    /// caller. The routine moves bytes with the DMA precompiles, permutes with the keccak-f
    /// precompile, and makes no fcall.
    ///
    /// # Safety
    ///
    /// `data` is readable for `len` bytes and `output` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_keccak256(
        data: *const u8,
        len: usize,
        output: *mut zkvm_interface::zkvm_keccak256_hash,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_keccak256"),
        )
    }

    /// ZisK's own `zkvm_sha256`, the assembly routine in its library
    /// (`ziskasm/zisklib/zkvm/sha256.zisk`) rather than ziskos's Rust export of that name: the
    /// transpiler replaces the `csrs` with a tail jump into the routine, which returns to the
    /// caller. The routine moves bytes with the DMA precompiles, compresses with the SHA-256
    /// precompile, and makes no fcall.
    ///
    /// # Safety
    ///
    /// `data` is readable for `len` bytes and `output` writable.
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zkvmcall_sha256(
        data: *const u8,
        len: usize,
        output: *mut zkvm_interface::zkvm_sha256_hash,
    ) -> zkvm_interface::zkvm_status {
        core::arch::naked_asm!(
            "csrs {id}, x0",
            "ret",
            id = const zisk_definitions::zkvmcall_id("zkvm_sha256"),
        )
    }

    /// A hint: the index a permutation with input `state` was cached under, or `u64::MAX`.
    /// Nothing proves it; the caller compares its own stored state with `state` in full
    /// before using the entry.
    ///
    /// # Safety
    ///
    /// `state` points to 25 readable, 8-aligned words.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn guest_zisk_keccakf_cache_get_index(state: *const [u64; 25]) -> u64 {
        // SAFETY: guaranteed by the caller.
        ziskos::zisklib::fcall_get_keccakf_cache_index(unsafe { &*state })
    }
}
