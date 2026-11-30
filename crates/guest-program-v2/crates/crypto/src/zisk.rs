//! The ZisK arm: ziskos's `zkvm_*` accelerators, used as they are where no path below replaces
//! them, declared by `zkvm-interface` and provided at link time by `bin/zisk`, which is
//! the only crate that links ziskos. Every buffer handed to ziskos is one of the interface's
//! 8-aligned types, since a misaligned syscall pointer panics the emulator.
//!
//! keccak256 goes through the repeat cache: the software memo by default, ZisK's keccak-f
//! cache fcalls with the `keccakf-cache` feature.
//! keccak256 runs on `keccak_f` (`parts::keccak256`) below 192 bytes and on the ZisK library's
//! assembly `zkvm_keccak256` from there on, rather than ziskos's export of that name, MODEXP on
//! `arith256_mod` and `arith384_mod` for a modulus below 2^384 (`modexp384`) and on `arith256`,
//! `add256` and a checked division hint above (`modexp_long`) instead of `zkvm_modexp`, BLAKE2F
//! on `blake2b_round` instead of `zkvm_blake2f` (`blake2b_round`), the BN254 pairing check on
//! the Fp2 operations instead of `zkvm_bn254_pairing` (`bn254_pairing`), the KZG point
//! evaluation on `kzg` instead of `zkvm_kzg_point_eval`, the BLS12-381 pairing check on
//! `bls12_pairing` instead of `zkvm_bls12_pairing`, G2 addition and the map to G2 on
//! `bls12_twist` instead of `zkvm_bls12_g2_add` and `zkvm_bls12_map_fp2_to_g2`, the map to
//! G1 on `bls12_g1` instead of `zkvm_bls12_map_fp_to_g1`, G1 addition, G1 MSM, ECADD and ECMUL
//! on the ZisK library's assembly `zkvm_bls12_g1_add`, `zkvm_bls12_g1_msm`, `zkvm_bn254_g1_add`
//! and `zkvm_bn254_g1_mul` rather than ziskos's exports of those names or `bn254_g1::add` and
//! `bn254_g1::mul`, and SHA-256 on the library's `zkvm_sha256` rather than ziskos's export of
//! that name.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

use zkvm_interface as zkvm;

use crate::blake2b_round;
use crate::bls_encoding::{pack, unpack};
use crate::bls12_g1;
use crate::bls12_g2_msm;
use crate::bls12_pairing;
use crate::bls12_twist;
use crate::bn254_pairing;
use crate::kzg;
use crate::modexp_long;
use crate::modexp384;
use crate::profile::accelerator;
use crate::secp256k1;
use crate::{
    Address, B256, BLS12_G1_MSM_PAIR_LEN, Crypto, KECCAK_EMPTY, KeccakState, MODEXP_MAX_LEN,
};

#[cfg(not(feature = "keccakf-cache"))]
use crate::keccak_memo::KeccakMemo;
#[cfg(feature = "keccakf-cache")]
use crate::keccakf_cache::{DEFAULT_MAX_CHUNKS, KeccakfBackend, KeccakfCache};

pub struct ZiskCrypto {
    #[cfg(not(feature = "keccakf-cache"))]
    memo: RefCell<KeccakMemo>,
    #[cfg(feature = "keccakf-cache")]
    cache: RefCell<KeccakfCache<ZiskKeccakf>>,
    /// BLS12_G2MSM's scratch, boxed on the first call: building a `ZiskCrypto` stores one empty
    /// pointer for it, and a block without G2 MSM allocates nothing.
    g2_msm: RefCell<Option<Box<bls12_g2_msm::Scratch>>>,
}

impl Default for ZiskCrypto {
    fn default() -> Self {
        Self::new()
    }
}

impl ZiskCrypto {
    pub fn new() -> Self {
        Self {
            #[cfg(not(feature = "keccakf-cache"))]
            memo: RefCell::new(KeccakMemo::default()),
            #[cfg(feature = "keccakf-cache")]
            cache: RefCell::new(KeccakfCache::new(ZiskKeccakf, DEFAULT_MAX_CHUNKS)),
            g2_msm: RefCell::new(None),
        }
    }

    #[cfg(not(feature = "keccakf-cache"))]
    fn keccak256_cached(&self, data: &[u8]) -> B256 {
        KeccakMemo::hash(&self.memo, data, keccak256_accelerated)
    }

    #[cfg(feature = "keccakf-cache")]
    fn keccak256_cached(&self, data: &[u8]) -> B256 {
        match self.cache.try_borrow_mut() {
            Ok(mut cache) => cache.keccak256(data),
            Err(_) => keccak256_accelerated(data),
        }
    }
}

struct Shared<T>(T);

// SAFETY: ZisK runs the guest on one thread.
unsafe impl<T> Sync for Shared<T> {}

/// MODEXP's long-path scratch, boxed on the first such call. Not a `ZiskCrypto` field: a
/// scratch reached through `self` keeps the crypto argument alive across
/// `evm::precompiles::run`'s MODEXP arm, and `run` then saves one more register on every
/// precompile call.
static LONG_MODEXP: Shared<RefCell<Option<Box<modexp_long::Scratch>>>> = Shared(RefCell::new(None));

/// [`LONG_MODEXP`]'s address, read with a load. Formed in place, it is a pc-relative `auipc` and
/// `addi` pair whose add ZisK prices by where the code sits: free only when the `auipc`'s result
/// is 8-aligned in FROPS's statics window and the `addi`'s immediate an 8-aligned 40 to 216, so
/// changes anywhere moved every long MODEXP call's cost by 12 at equal steps. The load costs the
/// same wherever the code sits.
static LONG_MODEXP_ADDRESS: Shared<*const Shared<RefCell<Option<Box<modexp_long::Scratch>>>>> =
    Shared(&raw const LONG_MODEXP);

/// Out of line: inlined into `ZiskCrypto::modexp`, it reshaped that function's registers, and
/// every call `modexp384` answers paid a step more.
#[inline(never)]
fn long_modexp(base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
    // SAFETY: the slot holds `LONG_MODEXP`'s address, a live static that is only borrowed
    // through its `RefCell`.
    let long_modexp = unsafe { &*core::ptr::read_volatile(&raw const LONG_MODEXP_ADDRESS.0) };
    match long_modexp.0.try_borrow_mut() {
        Ok(mut scratch) => {
            let scratch = scratch.get_or_insert_with(modexp_long::Scratch::boxed);
            accelerator(|| modexp_long::modexp(base, exponent, modulus, out, scratch))
        }
        Err(_) => accelerator(|| {
            modexp_long::modexp(
                base,
                exponent,
                modulus,
                out,
                &mut modexp_long::Scratch::boxed(),
            )
        }),
    }
}

fn succeeded(status: zkvm::zkvm_status) -> bool {
    status == zkvm::zkvm_status_ZKVM_EOK
}

/// The shortest message keccak256 hands the ZisK library's routine. The routine XORs each block
/// after the first in two steps a word, where our sponge loads, XORs and stores in three, and it
/// XORs the padded last block whole, where our sponge XORs four words at a time up to the padding
/// byte. It sets up at more cost than our sponge, so it costs less only from one block and a
/// 56-byte tail on; under ziskemu a threshold of 160 or 224 bytes costs more than 192.
const KECCAK_ROUTINE_MIN_LEN: usize = 192;

/// keccak256 on our sponge over `keccak_f` below [`KECCAK_ROUTINE_MIN_LEN`] bytes, and on the ZisK
/// library's assembly `zkvm_keccak256` from there on.
fn keccak256_accelerated(data: &[u8]) -> B256 {
    if data.len() < KECCAK_ROUTINE_MIN_LEN {
        return crate::parts::keccak256(data, keccak_f);
    }
    keccak256_routine(data)
}

/// The longest message that starts off an 8-byte boundary and is copied to an aligned stack
/// buffer before the routine reads it: every witness node fits (at most 1,024 bytes,
/// `MAX_BYTES_PER_WITNESS_NODE`).
const ROUTINE_ALIGNED_COPY_MAX: usize = 1 << 10;

/// Out of line, so the routine's output buffer stays out of the frames the short path is
/// inlined into. The routine reads every block after the first with 8-byte loads where the
/// message lies, and ZisK bills a misaligned load about 160 in the input region and about 100
/// in RAM, against 14 for an aligned one in RAM. Witness nodes, hashed in place in the input,
/// mostly start off an 8-byte boundary, so such a message is first copied to an aligned buffer
/// (one DMA copy) and the routine reads the copy.
#[inline(never)]
fn keccak256_routine(data: &[u8]) -> B256 {
    if data.as_ptr().cast::<u64>().is_aligned() {
        return keccak256_routine_at(data);
    }
    if data.len() > ROUTINE_ALIGNED_COPY_MAX {
        return keccak256_routine_long(data);
    }
    let mut buffer = core::mem::MaybeUninit::<[u64; ROUTINE_ALIGNED_COPY_MAX / 8]>::uninit();
    let copy = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: `data` is readable and `buffer` writable for `data.len()` bytes (at most its
    // size), the two do not overlap, and the slice covers only the bytes just written.
    let aligned = unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), copy, data.len());
        core::slice::from_raw_parts(copy, data.len())
    };
    keccak256_routine_at(aligned)
}

/// [`keccak256_routine`]'s aligned copy of a message longer than its stack buffer (contract
/// code, hashed in place in the input, and long KECCAK256 ranges). It grows to the longest such
/// message and is kept for the run: the guest's allocator never takes memory back.
static ROUTINE_SCRATCH: Shared<RefCell<Vec<u64>>> = Shared(RefCell::new(Vec::new()));

/// [`keccak256_routine`] for a misaligned message longer than the stack buffer: the copy goes
/// to [`ROUTINE_SCRATCH`]; if that is in use, the routine reads the message where it lies.
#[inline(never)]
fn keccak256_routine_long(data: &[u8]) -> B256 {
    let Ok(mut scratch) = ROUTINE_SCRATCH.0.try_borrow_mut() else {
        return keccak256_routine_at(data);
    };
    let words = data.len().div_ceil(8);
    if scratch.capacity() < words {
        // The scratch stays empty (its words are written through the pointer only), so
        // `reserve_exact` sets its capacity to at least this.
        let grown = words.max(2 * scratch.capacity());
        scratch.reserve_exact(grown);
    }
    let copy = scratch.as_mut_ptr().cast::<u8>();
    // SAFETY: the scratch holds at least `words` words, so it is writable for `data.len()`
    // bytes; it does not overlap `data`, and the slice covers only the bytes just written.
    let aligned = unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), copy, data.len());
        core::slice::from_raw_parts(copy, data.len())
    };
    keccak256_routine_at(aligned)
}

/// The output is left uninitialized: the routine writes all 32 bytes, and zeroing them first is a
/// DMA memset a call.
#[inline(always)]
fn keccak256_routine_at(data: &[u8]) -> B256 {
    let mut hash = core::mem::MaybeUninit::<zkvm::zkvm_keccak256_hash>::uninit();
    // SAFETY: `data` is readable for its length and `hash` is aligned and writable; always EOK.
    accelerator(|| unsafe {
        guest_zkvmcall_keccak256(data.as_ptr(), data.len(), hash.as_mut_ptr())
    });
    // SAFETY: the routine wrote the whole hash.
    B256(unsafe { hash.assume_init() }.data)
}

/// [`keccak256_routine`] writing the hash to `out`, for a witness entry
/// ([`Crypto::keccak256_entry`]): out of line for the same reason.
#[cfg(not(feature = "keccakf-cache"))]
#[inline(never)]
fn keccak256_routine_entry<'o>(
    data: &[u8],
    out: &'o mut core::mem::MaybeUninit<B256>,
) -> &'o mut B256 {
    keccak256_routine_to(data, out)
}

/// [`keccak256_routine`]'s body with the hash written to `out` and returned. The by-value
/// functions keep their own bodies: each returns the routine's hash straight from its call,
/// which LLVM then writes to the caller's slot, where a hash read back from `out` takes a copy
/// and a frame a call.
#[cfg(not(feature = "keccakf-cache"))]
#[inline(always)]
fn keccak256_routine_to<'o>(
    data: &[u8],
    out: &'o mut core::mem::MaybeUninit<B256>,
) -> &'o mut B256 {
    if data.as_ptr().cast::<u64>().is_aligned() {
        return keccak256_routine_at_to(data, out);
    }
    if data.len() > ROUTINE_ALIGNED_COPY_MAX {
        return keccak256_routine_long_to(data, out);
    }
    let mut buffer = core::mem::MaybeUninit::<[u64; ROUTINE_ALIGNED_COPY_MAX / 8]>::uninit();
    let copy = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: `data` is readable and `buffer` writable for `data.len()` bytes (at most its
    // size), the two do not overlap, and the slice covers only the bytes just written.
    let aligned = unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), copy, data.len());
        core::slice::from_raw_parts(copy, data.len())
    };
    keccak256_routine_at_to(aligned, out)
}

/// [`keccak256_routine_long`] writing the hash to `out`.
#[cfg(not(feature = "keccakf-cache"))]
#[inline(never)]
fn keccak256_routine_long_to<'o>(
    data: &[u8],
    out: &'o mut core::mem::MaybeUninit<B256>,
) -> &'o mut B256 {
    let Ok(mut scratch) = ROUTINE_SCRATCH.0.try_borrow_mut() else {
        return keccak256_routine_at_to(data, out);
    };
    let words = data.len().div_ceil(8);
    if scratch.capacity() < words {
        // The scratch stays empty (its words are written through the pointer only), so
        // `reserve_exact` sets its capacity to at least this.
        let grown = words.max(2 * scratch.capacity());
        scratch.reserve_exact(grown);
    }
    let copy = scratch.as_mut_ptr().cast::<u8>();
    // SAFETY: the scratch holds at least `words` words, so it is writable for `data.len()`
    // bytes; it does not overlap `data`, and the slice covers only the bytes just written.
    let aligned = unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), copy, data.len());
        core::slice::from_raw_parts(copy, data.len())
    };
    keccak256_routine_at_to(aligned, out)
}

/// [`keccak256_routine_at`] writing the hash straight to `out`.
#[cfg(not(feature = "keccakf-cache"))]
#[inline(always)]
fn keccak256_routine_at_to<'o>(
    data: &[u8],
    out: &'o mut core::mem::MaybeUninit<B256>,
) -> &'o mut B256 {
    // `zkvm_keccak256_hash` is 32 bytes, as `B256` is, which is also 8-aligned.
    const {
        assert!(
            size_of::<zkvm::zkvm_keccak256_hash>() == size_of::<B256>()
                && align_of::<zkvm::zkvm_keccak256_hash>() <= align_of::<B256>()
        )
    };
    // SAFETY: `data` is readable for its length and `out` is 32 writable, aligned bytes; always
    // EOK.
    accelerator(|| unsafe {
        guest_zkvmcall_keccak256(
            data.as_ptr(),
            data.len(),
            out.as_mut_ptr().cast::<zkvm::zkvm_keccak256_hash>(),
        )
    });
    // SAFETY: the routine wrote all 32 bytes of `out`, and any bytes are a valid `B256`.
    unsafe { out.assume_init_mut() }
}

/// `parts::keccak256_resumed_from` over `keccak_f`, out of line for
/// [`ZiskCrypto::keccak256_resumed`].
#[inline(never)]
fn resumed_from(state: &KeccakState, rest: &[u8]) -> B256 {
    crate::parts::keccak256_resumed_from(state, rest, keccak_f)
}

unsafe extern "C" {
    /// ziskos's keccak-f syscall wrapper, exported unmangled (`syscalls/keccakf.rs`).
    fn syscall_keccak_f(state: *mut [u64; 25]);
    /// ziskos's SHA-256 compression syscall wrapper, exported unmangled
    /// (`syscalls/sha256f.rs`): the state and the block as two operands, each 8-aligned.
    fn syscall_sha256_f(state: *mut [u64; 4], input: *const [u64; 8]);
}

#[cfg(feature = "keccakf-cache")]
unsafe extern "C" {
    /// `bin/zisk`'s wrappers of the cache fcalls 24 and 25.
    fn guest_zisk_keccakf_cache_set_index(index: u64);
    fn guest_zisk_keccakf_cache_get_index(state: *const [u64; 25]) -> u64;
}

fn keccak_f(state: &mut [u64; 25]) {
    // SAFETY: `state` is 25 aligned, writable words.
    accelerator(|| unsafe { syscall_keccak_f(state) });
}

fn sha256_f(state: &mut [u64; 4], block: &[u64; 8]) {
    // SAFETY: both pointers are to aligned arrays of the sizes the syscall reads and writes,
    // alive for the call.
    accelerator(|| unsafe { syscall_sha256_f(state, block) });
}

#[cfg(feature = "keccakf-cache")]
struct ZiskKeccakf;

#[cfg(feature = "keccakf-cache")]
impl KeccakfBackend for ZiskKeccakf {
    fn permute(&mut self, state: &mut [u64; 25]) {
        keccak_f(state);
    }

    fn request_cache_index(&mut self, index: u64) {
        // SAFETY: a value argument; the caller never passes the reserved u64::MAX.
        unsafe { guest_zisk_keccakf_cache_set_index(index) };
    }

    fn cached_index(&mut self, state: &[u64; 25]) -> u64 {
        // SAFETY: `state` is 25 aligned, readable words.
        unsafe { guest_zisk_keccakf_cache_get_index(state) }
    }
}

unsafe extern "C" {
    /// `bin/zisk`'s thunk into the ZisK library's assembly `zkvm_bls12_g1_msm`, cheaper than
    /// ziskos's Rust export of that name.
    fn guest_zkvmcall_bls12_g1_msm(
        pairs: *const zkvm::zkvm_bls12_381_g1_msm_pair,
        num_pairs: usize,
        result: *mut zkvm::zkvm_bls12_381_g1_point,
    ) -> zkvm::zkvm_status;
    /// The same for `zkvm_bls12_g1_add`.
    fn guest_zkvmcall_bls12_g1_add(
        p1: *const zkvm::zkvm_bls12_381_g1_point,
        p2: *const zkvm::zkvm_bls12_381_g1_point,
        result: *mut zkvm::zkvm_bls12_381_g1_point,
    ) -> zkvm::zkvm_status;
    /// The same for `zkvm_bn254_g1_mul`, cheaper than `bn254_g1::mul`.
    fn guest_zkvmcall_bn254_g1_mul(
        point: *const zkvm::zkvm_bn254_g1_point,
        scalar: *const zkvm::zkvm_bn254_scalar,
        result: *mut zkvm::zkvm_bn254_g1_point,
    ) -> zkvm::zkvm_status;
    /// The same for `zkvm_bn254_g1_add`, cheaper than `bn254_g1::add`.
    fn guest_zkvmcall_bn254_g1_add(
        p1: *const zkvm::zkvm_bn254_g1_point,
        p2: *const zkvm::zkvm_bn254_g1_point,
        result: *mut zkvm::zkvm_bn254_g1_point,
    ) -> zkvm::zkvm_status;
    /// The same for `zkvm_keccak256`, cheaper than `parts::keccak256` over `keccak_f` on long
    /// messages.
    fn guest_zkvmcall_keccak256(
        data: *const u8,
        len: usize,
        output: *mut zkvm::zkvm_keccak256_hash,
    ) -> zkvm::zkvm_status;
    /// The same for `zkvm_sha256`, cheaper than ziskos's Rust export of that name.
    fn guest_zkvmcall_sha256(
        data: *const u8,
        len: usize,
        output: *mut zkvm::zkvm_sha256_hash,
    ) -> zkvm::zkvm_status;
}

/// ECADD on the ZisK library's routine. Out of line, as `bn254_g1::add` is: inlined into
/// `evm::precompiles::run`, its buffers would reshape that frame, and every ECRECOVER call would
/// pay for it.
#[inline(never)]
fn bn254_g1_add(p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]> {
    let p1 = zkvm::zkvm_bn254_g1_point { data: *p1 };
    let p2 = zkvm::zkvm_bn254_g1_point { data: *p2 };
    let mut sum = zkvm::zkvm_bn254_g1_point { data: [0; 64] };
    // SAFETY: aligned inputs and output.
    let status = unsafe { guest_zkvmcall_bn254_g1_add(&p1, &p2, &mut sum) };
    succeeded(status).then_some(sum.data)
}

/// ECMUL on the ZisK library's routine. Out of line, as `bn254_g1::mul` is: inlined into
/// `evm::precompiles::run`, its buffers would reshape that frame, and every ECRECOVER call would
/// pay for it.
#[inline(never)]
fn bn254_g1_mul(point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]> {
    let point = zkvm::zkvm_bn254_g1_point { data: *point };
    let scalar = zkvm::zkvm_bn254_scalar { data: *scalar };
    let mut product = zkvm::zkvm_bn254_g1_point { data: [0; 64] };
    // SAFETY: aligned inputs and output.
    let status = unsafe { guest_zkvmcall_bn254_g1_mul(&point, &scalar, &mut product) };
    succeeded(status).then_some(product.data)
}

impl Crypto for ZiskCrypto {
    fn keccak256(&self, data: &[u8]) -> B256 {
        if data.is_empty() {
            return KECCAK_EMPTY;
        }
        self.keccak256_cached(data)
    }

    /// [`Crypto::keccak256`]'s path, which also memoizes the opcode's other inputs shorter
    /// than 64 bytes.
    #[cfg(not(feature = "keccakf-cache"))]
    fn keccak256_opcode(&self, data: &[u8]) -> B256 {
        if data.is_empty() {
            return KECCAK_EMPTY;
        }
        KeccakMemo::hash_opcode(&self.memo, data, keccak256_accelerated)
    }

    fn keccak256_parts(&self, parts: &[&[u8]]) -> B256 {
        crate::parts::keccak256_parts(parts, keccak_f)
    }

    /// On our sponge (`parts::keccak256_keeping`), since the library routine keeps no state, with
    /// the message read where it lies: an aligned copy first costs more than the misaligned reads
    /// it saves. A message with no whole block to keep goes the usual way. Out of line, so that the
    /// witness index's loop keeps its shape.
    #[inline(never)]
    fn keccak256_keeping(&self, data: &[u8], kept: &mut [KeccakState]) -> (B256, usize) {
        if data.len() < crate::parts::KECCAK_RATE || kept.is_empty() {
            return (self.keccak256(data), 0);
        }
        crate::parts::keccak256_keeping(data, kept, keccak_f)
    }

    /// No memo ([`Crypto::keccak256_entry`]): our sponge below [`KECCAK_ROUTINE_MIN_LEN`] bytes,
    /// the library routine from there on, each writing its hash to `out`. With the keccak-f
    /// cache, entries go through it as every other message does.
    #[cfg(not(feature = "keccakf-cache"))]
    fn keccak256_entry<'o>(
        &self,
        data: &[u8],
        out: &'o mut core::mem::MaybeUninit<B256>,
    ) -> &'o mut B256 {
        if data.is_empty() {
            return out.write(KECCAK_EMPTY);
        }
        if data.len() < KECCAK_ROUTINE_MIN_LEN {
            return crate::parts::keccak256_into(data, keccak_f, out);
        }
        keccak256_routine_entry(data, out)
    }

    /// [`ZiskCrypto::keccak256_keeping`] with its hash written to `out`. Out of line, as that one
    /// is.
    #[inline(never)]
    fn keccak256_keeping_entry<'o>(
        &self,
        data: &[u8],
        kept: &mut [KeccakState],
        out: &'o mut core::mem::MaybeUninit<B256>,
    ) -> (&'o mut B256, usize) {
        if data.len() < crate::parts::KECCAK_RATE || kept.is_empty() {
            return (self.keccak256_entry(data, out), 0);
        }
        crate::parts::keccak256_keeping_into(data, kept, keccak_f, out)
    }

    /// From the kept state with no compare, out of line ([`resumed_from`]); hashed in two parts
    /// when no state is kept for that many blocks.
    fn keccak256_resumed_after(
        &self,
        original: &[u8],
        blocks: usize,
        rest: &[u8],
        kept: &[KeccakState],
    ) -> B256 {
        match crate::parts::state_after(original, blocks, kept) {
            Some(state) => resumed_from(state, rest),
            None => {
                let prefix = original
                    .get(..blocks.saturating_mul(crate::parts::KECCAK_RATE))
                    .unwrap_or(original);
                self.keccak256_parts(&[prefix, rest])
            }
        }
    }

    /// Both messages are compared and read where they lie. The sponge is out of line
    /// ([`resumed_from`]), so a message that shares no block goes to `keccak256` without paying
    /// for the registers the sponge saves.
    #[inline(always)]
    fn keccak256_resumed(&self, data: &[u8], original: &[u8], kept: &[KeccakState]) -> B256 {
        let shared = crate::parts::shared_blocks(data, original, kept.len());
        match (
            shared.checked_sub(1).and_then(|last| kept.get(last)),
            data.get(shared * crate::parts::KECCAK_RATE..),
        ) {
            (Some(state), Some(rest)) => resumed_from(state, rest),
            _ => self.keccak256(data),
        }
    }

    fn sha256(&self, data: &[u8]) -> B256 {
        // Uninitialized, as in `keccak256_routine_at`: the routine writes all 32 bytes.
        let mut hash = core::mem::MaybeUninit::<zkvm::zkvm_sha256_hash>::uninit();
        // SAFETY: `data` is readable for its length and `hash` is aligned and writable; always EOK.
        accelerator(|| unsafe {
            guest_zkvmcall_sha256(data.as_ptr(), data.len(), hash.as_mut_ptr())
        });
        // SAFETY: the routine wrote the whole hash.
        B256(unsafe { hash.assume_init() }.data)
    }

    fn sha256_parts(&self, parts: &[&[u8]]) -> B256 {
        crate::parts::sha256_parts(parts, sha256_f)
    }

    fn sha256_pair(
        &self,
        block: &[u64; 8],
        constants: &crate::parts::Sha256PairConstants,
    ) -> [u64; 4] {
        crate::parts::sha256_pair(block, constants, sha256_f)
    }

    fn ripemd160(&self, data: &[u8]) -> [u8; 20] {
        let mut padded = zkvm::zkvm_ripemd160_hash { data: [0; 32] };
        // SAFETY: as for keccak256; always EOK.
        accelerator(|| unsafe { zkvm::zkvm_ripemd160(data.as_ptr(), data.len(), &mut padded) });
        // ziskos writes 12 zero bytes and then the digest (`lib/ripemd160.rs`).
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&padded.data[12..]);
        hash
    }

    fn secp256k1_recover(&self, msg: &B256, sig: &[u8; 64], recovery_id: u8) -> Option<Address> {
        let key = match accelerator(|| secp256k1::recover(&msg.0, sig, recovery_id)) {
            secp256k1::Recovery::Key(key) => key,
            secp256k1::Recovery::Rejected => return None,
        };
        Address::from_slice(self.keccak256(&key).0.get(12..)?)
    }

    fn secp256r1_verify(&self, msg: &B256, sig: &[u8; 64], public_key: &[u8; 64]) -> bool {
        let msg = zkvm::zkvm_secp256r1_hash { data: msg.0 };
        let sig = zkvm::zkvm_secp256r1_signature { data: *sig };
        let key = zkvm::zkvm_secp256r1_pubkey { data: *public_key };
        let mut verified = false;
        // SAFETY: aligned inputs and a valid bool output.
        let status =
            accelerator(|| unsafe { zkvm::zkvm_secp256r1_verify(&msg, &sig, &key, &mut verified) });
        succeeded(status) && verified
    }

    fn modexp(&self, base: &[u8], exponent: &[u8], modulus: &[u8], out: &mut [u8]) -> bool {
        // Also keeps ziskos inside its fcall limits: past them the emulator panics.
        if base.len() > MODEXP_MAX_LEN
            || exponent.len() > MODEXP_MAX_LEN
            || modulus.len() > MODEXP_MAX_LEN
            || out.len() != modulus.len()
        {
            return false;
        }
        // The caller's buffer is reused from call to call, and `modexp384` writes only the
        // low bytes of a result.
        out.fill(0);
        if modulus.is_empty() {
            return true;
        }
        if accelerator(|| modexp384::modexp(base, exponent, modulus, out)) {
            return true;
        }
        // Within the lengths checked above, every modulus `modexp384` declines (above 48
        // significant bytes) is one `modexp_long` takes (up to 1,024).
        long_modexp(base, exponent, modulus, out)
    }

    fn bn254_g1_add(&self, p1: &[u8; 64], p2: &[u8; 64]) -> Option<[u8; 64]> {
        accelerator(|| bn254_g1_add(p1, p2))
    }

    fn bn254_g1_mul(&self, point: &[u8; 64], scalar: &[u8; 32]) -> Option<[u8; 64]> {
        accelerator(|| bn254_g1_mul(point, scalar))
    }

    fn bn254_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        accelerator(|| bn254_pairing::pairing_check(pairs))
    }

    fn blake2f(&self, rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: &[u64; 2], last: bool) {
        accelerator(|| blake2b_round::compress(rounds, h, m, t, last));
    }

    fn kzg_point_evaluation(
        &self,
        commitment: &[u8; 48],
        z: &[u8; 32],
        y: &[u8; 32],
        proof: &[u8; 48],
    ) -> bool {
        accelerator(|| kzg::verify(commitment, z, y, proof))
    }

    fn bls12_g1_add(&self, p1: &[u8; 128], p2: &[u8; 128]) -> Option<[u8; 128]> {
        let p1 = zkvm::zkvm_bls12_381_g1_point { data: pack(p1)? };
        let p2 = zkvm::zkvm_bls12_381_g1_point { data: pack(p2)? };
        let mut sum = zkvm::zkvm_bls12_381_g1_point { data: [0; 96] };
        // SAFETY: aligned inputs and output.
        let status = accelerator(|| unsafe { guest_zkvmcall_bls12_g1_add(&p1, &p2, &mut sum) });
        succeeded(status).then(|| unpack(&sum.data))
    }

    fn bls12_g1_msm(&self, pairs: &[u8]) -> Option<[u8; 128]> {
        if pairs.is_empty() || !pairs.len().is_multiple_of(BLS12_G1_MSM_PAIR_LEN) {
            return None;
        }
        let mut aligned = Vec::with_capacity(pairs.len() / BLS12_G1_MSM_PAIR_LEN);
        for pair in pairs.as_chunks::<BLS12_G1_MSM_PAIR_LEN>().0 {
            let (point, scalar) = pair.split_at(128);
            aligned.push(zkvm::zkvm_bls12_381_g1_msm_pair {
                point: zkvm::zkvm_bls12_381_g1_point {
                    data: pack::<128, 96>(point.try_into().ok()?)?,
                },
                scalar: zkvm::zkvm_bls12_381_scalar {
                    data: scalar.try_into().ok()?,
                },
            });
        }
        let mut sum = zkvm::zkvm_bls12_381_g1_point { data: [0; 96] };
        // SAFETY: `aligned` holds `aligned.len()` pairs of the interface's type.
        let status = accelerator(|| unsafe {
            guest_zkvmcall_bls12_g1_msm(aligned.as_ptr(), aligned.len(), &mut sum)
        });
        succeeded(status).then(|| unpack(&sum.data))
    }

    fn bls12_g2_add(&self, p1: &[u8; 256], p2: &[u8; 256]) -> Option<[u8; 256]> {
        accelerator(|| bls12_twist::add_points(p1, p2))
    }

    fn bls12_g2_msm(&self, pairs: &[u8]) -> Option<[u8; 256]> {
        match self.g2_msm.try_borrow_mut() {
            Ok(mut scratch) => {
                let scratch = scratch.get_or_insert_with(|| Box::new(bls12_g2_msm::Scratch::new()));
                accelerator(|| bls12_g2_msm::msm(pairs, scratch))
            }
            Err(_) => accelerator(|| bls12_g2_msm::msm(pairs, &mut bls12_g2_msm::Scratch::new())),
        }
    }

    fn bls12_pairing_check(&self, pairs: &[u8]) -> Option<bool> {
        accelerator(|| bls12_pairing::pairing_check(pairs))
    }

    fn bls12_map_fp_to_g1(&self, fp: &[u8; 64]) -> Option<[u8; 128]> {
        accelerator(|| bls12_g1::map_fp_to_g1(fp))
    }

    fn bls12_map_fp2_to_g2(&self, fp2: &[u8; 128]) -> Option<[u8; 256]> {
        accelerator(|| bls12_twist::map_fp2_to_g2(fp2))
    }
}
