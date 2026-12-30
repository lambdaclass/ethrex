//! keccak256 and sha256 of the concatenation of several byte strings, absorbed where they lie,
//! over a raw keccak-f permutation or sha256 compression, and keccak256 of one byte string over
//! the same sponge. The ZisK arm runs them on ziskos's `syscall_keccak_f` and
//! `syscall_sha256_f`, so an item too large to copy (a transaction in a trie leaf, a list of
//! requests) is hashed without a heap copy. Partial blocks wait in an 8-aligned buffer on the
//! stack.
//!
//! Each gives the bytes the one-shot hash gives over the joined parts: the padding is the
//! same (keccak's pad10*1 with domain bit 0x01; sha256's 0x80, zeros and the bit length), and
//! the state words are laid out the way ziskos's own `keccak256` and `sha256` lay them out.
//! The keccak sponge hands keccak-f the same states, in the same order, as ziskos's
//! `keccak256`; `keccak_sponges_permute_the_states_zisklib_keccak256_permutes` pins it.
//!
//! `keccak256_keeping` keeps the sponge states after a message's leading blocks, and
//! `keccak256_resumed` hashes another message from the last of them its own leading blocks still
//! match: the post-state root re-hashes an edited trie node from the state its unchanged leading
//! blocks left when the witness index hashed the node.
//!
//! The `unsafe` code here runs under Miri (.github/scripts/miri.sh, `parts::tests::miri_`), so
//! every block must say why it is sound.
#![deny(clippy::undocumented_unsafe_blocks)]

use core::mem::MaybeUninit;

use crate::{B256, KeccakState};

/// keccak256's rate: the bytes a block absorbs.
pub const KECCAK_RATE: usize = 136;
const KECCAK_RATE_WORDS: usize = KECCAK_RATE / 8;
const SHA256_BLOCK: usize = 64;

/// SHA-256's initial hash values (FIPS 180-4, 5.3.3).
const SHA256_INIT: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// A block being filled, 8-aligned so its words load aligned.
#[repr(C, align(8))]
struct Pending<const N: usize> {
    bytes: [u8; N],
    filled: usize,
}

impl<const N: usize> Pending<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            filled: 0,
        }
    }

    /// Feeds `data` in order: full blocks of it go to `block` where they lie when they are
    /// 8-aligned, through this buffer otherwise (on ZisK one aligned copy costs less than
    /// reading the words misaligned), and only the bytes that do not complete a block wait.
    fn absorb(&mut self, mut data: &[u8], mut block: impl FnMut(&[u8; N])) {
        if self.filled > 0 {
            let room = N - self.filled;
            let (head, rest) = data.split_at(room.min(data.len()));
            if let Some(slot) = self.bytes.get_mut(self.filled..self.filled + head.len()) {
                slot.copy_from_slice(head);
            }
            self.filled += head.len();
            data = rest;
            if self.filled < N {
                return;
            }
            block(&self.bytes);
            self.filled = 0;
        }
        let (blocks, tail) = data.as_chunks::<N>();
        for full in blocks {
            if full.as_ptr().cast::<u64>().is_aligned() {
                block(full);
            } else {
                self.bytes.copy_from_slice(full);
                block(&self.bytes);
            }
        }
        if let Some(slot) = self.bytes.get_mut(..tail.len()) {
            slot.copy_from_slice(tail);
        }
        self.filled = tail.len();
    }

    /// The waiting bytes, zero-padded to a block.
    fn tail(&mut self) -> &mut [u8; N] {
        if let Some(rest) = self.bytes.get_mut(self.filled..) {
            rest.fill(0);
        }
        &mut self.bytes
    }
}

/// The bytes of `words`: each word's little-endian bytes on a little-endian target (ZisK and
/// every test host), the order in which the sponge reads its lanes.
fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: a u64 slice is readable as bytes over the same span; u8 has no alignment or
    // validity requirement.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
}

fn as_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as in `as_bytes`, and every byte pattern is a valid u64.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) }
}

fn xor_block(state: &mut [u64; 25], block: &[u8]) {
    for (lane, word) in state.iter_mut().zip(block.as_chunks::<8>().0) {
        *lane ^= u64::from_le_bytes(*word);
    }
}

#[repr(C, align(8))]
struct AlignedBlock([u8; KECCAK_RATE]);

/// keccak256's sponge over `permute`, the keccak-f[1600] permutation over 25 lanes. Until the
/// first permutation the state is zero, so absorbing is a copy (one DMA operation on ZisK)
/// instead of 17 loads, XORs and stores per block, and after it the padded last block XORs in
/// only the words up to its padding byte. The callers track whether the state is still zero
/// in a local, which LLVM keeps in a register: a field of the state's struct would be loaded
/// and stored around every permutation, whose syscall may write any memory.
struct KeccakSponge<P> {
    state: [u64; 25],
    permute: P,
}

impl<P: FnMut(&mut [u64; 25])> KeccakSponge<P> {
    fn new(permute: P) -> Self {
        Self {
            state: [0; 25],
            permute,
        }
    }

    /// Absorbs the first block into the zero state.
    #[inline(always)]
    fn copy_in(&mut self, block: &[u8; KECCAK_RATE]) {
        if let Some(rate) = as_bytes_mut(&mut self.state).get_mut(..KECCAK_RATE) {
            rate.copy_from_slice(block);
        }
        (self.permute)(&mut self.state);
    }

    /// Absorbs a later block, whose words are read where they lie, so they should be
    /// 8-aligned.
    #[inline(always)]
    fn xor_in(&mut self, block: &[u8; KECCAK_RATE]) {
        xor_block(&mut self.state, block);
        (self.permute)(&mut self.state);
    }

    /// Absorbs the whole blocks at the start of `data` into the zero state and returns the
    /// rest. A misaligned block after the first is copied to an aligned buffer before its words
    /// are read: on ZisK one copy costs less than 17 misaligned loads. Out of line: the XOR
    /// holds a block's words in registers, and a message shorter than a block should not pay
    /// for saving them.
    #[inline(never)]
    fn absorb_blocks<'a>(&mut self, data: &'a [u8]) -> &'a [u8] {
        let Some((first, mut data)) = data.split_first_chunk::<KECCAK_RATE>() else {
            return data;
        };
        self.copy_in(first);
        while let Some((block, rest)) = data.split_first_chunk::<KECCAK_RATE>() {
            if block.as_ptr().cast::<u64>().is_aligned() {
                self.xor_in(block);
            } else {
                let aligned = AlignedBlock(*block);
                // Without the barrier LLVM drops the copy and loads the words from `block`.
                self.xor_in(&core::hint::black_box(&aligned).0);
            }
            data = rest;
        }
        data
    }

    /// Pads `tail`, the bytes after the message's last whole block, into the state, permutes
    /// and squeezes the hash. `fresh`: no block was absorbed, so the state is zero.
    #[inline(always)]
    fn finish(&mut self, tail: &[u8], fresh: bool) -> B256 {
        let mut hash = MaybeUninit::uninit();
        *self.finish_into(tail, fresh, &mut hash)
    }

    /// [`KeccakSponge::finish`] with the hash written to `out` ([`squeeze_into`]).
    #[inline(always)]
    fn finish_into<'o>(
        &mut self,
        tail: &[u8],
        fresh: bool,
        out: &'o mut MaybeUninit<B256>,
    ) -> &'o mut B256 {
        if fresh {
            pad_into(&mut self.state, tail);
        } else {
            // Past the padding byte `last` is zero and XORs in as nothing, so its first 16
            // words go in four at a time, up to the group holding that byte (one bound check
            // per four words), and the 17th goes in unchecked.
            let mut last = [0u64; KECCAK_RATE_WORDS];
            pad_into(&mut last, tail);
            let groups = (tail.len() / 8 + 1).div_ceil(4);
            for (lanes, words) in self
                .state
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(last.as_chunks::<4>().0)
                .take(groups)
            {
                for (lane, word) in lanes.iter_mut().zip(words) {
                    *lane ^= word;
                }
            }
            self.state[KECCAK_RATE_WORDS - 1] ^= last[KECCAK_RATE_WORDS - 1];
        }
        self.state[KECCAK_RATE_WORDS - 1] ^= 0x80 << 56;
        (self.permute)(&mut self.state);
        squeeze_into(&self.state, out)
    }
}

/// Writes `tail`, then keccak's first padding byte 0x01, over the zero bytes at the start of
/// `words`.
fn pad_into(words: &mut [u64], tail: &[u8]) {
    let bytes = as_bytes_mut(words);
    if let Some(slot) = bytes.get_mut(..tail.len()) {
        slot.copy_from_slice(tail);
    }
    if let Some(byte) = bytes.get_mut(tail.len()) {
        *byte = 0x01;
    }
}

/// `keccak256(data)`, with `permute` the keccak-f[1600] permutation over 25 lanes.
pub fn keccak256(data: &[u8], permute: impl FnMut(&mut [u64; 25])) -> B256 {
    let mut hash = MaybeUninit::uninit();
    *keccak256_into(data, permute, &mut hash)
}

/// [`keccak256`] with the hash written to `out` ([`squeeze_into`]) and returned.
pub fn keccak256_into<'o>(
    data: &[u8],
    permute: impl FnMut(&mut [u64; 25]),
    out: &'o mut MaybeUninit<B256>,
) -> &'o mut B256 {
    let mut sponge = KeccakSponge::new(permute);
    if data.len() < KECCAK_RATE {
        return sponge.finish_into(data, true, out);
    }
    let tail = sponge.absorb_blocks(data);
    sponge.finish_into(tail, false, out)
}

/// `keccak256(concat(parts))`, with `permute` the keccak-f[1600] permutation over 25 lanes.
pub fn keccak256_parts(parts: &[&[u8]], permute: impl FnMut(&mut [u64; 25])) -> B256 {
    let mut sponge = KeccakSponge::new(permute);
    let mut fresh = true;
    let mut pending = Pending::<KECCAK_RATE>::new();
    for part in parts {
        pending.absorb(part, |block| {
            if fresh {
                sponge.copy_in(block);
            } else {
                sponge.xor_in(block);
            }
            fresh = false;
        });
    }
    sponge.finish(
        pending.bytes.get(..pending.filled).unwrap_or_default(),
        fresh,
    )
}

/// A point no memory access moves across. In a block's XOR it holds LLVM to four words in flight:
/// left alone, it loads a whole block ahead into callee-saved registers, which the function then
/// saves and restores on every call.
#[inline(always)]
fn fence() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// `into`'s 17 rate lanes set to `from`'s XORed with `block`'s words, four lanes at a time.
#[inline(always)]
fn absorb_rate(into: &mut KeccakState, from: &KeccakState, block: &[u8; KECCAK_RATE]) {
    for (at, word) in block.as_chunks::<8>().0.iter().enumerate() {
        if let (Some(lane), Some(previous)) = (into.get_mut(at), from.get(at)) {
            *lane = previous ^ u64::from_le_bytes(*word);
        }
        if at % 4 == 3 {
            fence();
        }
    }
}

/// [`xor_block`] of a whole block, four lanes at a time ([`absorb_rate`]).
#[inline(always)]
fn xor_rate(state: &mut KeccakState, block: &[u8; KECCAK_RATE]) {
    for (at, word) in block.as_chunks::<8>().0.iter().enumerate() {
        if let Some(lane) = state.get_mut(at) {
            *lane ^= u64::from_le_bytes(*word);
        }
        if at % 4 == 3 {
            fence();
        }
    }
}

/// `r` handed back through an empty `asm!` on ZisK, `black_box` elsewhere: LLVM cannot read
/// through it before this point. A block passed through it after a permutation is read then, not
/// all up front (nothing the permutation writes could change it), and a padded block is read from
/// its own bytes, not forwarded from the message's, which may lie off a word. Unlike `black_box`,
/// which stores the pointer to the stack and loads it back, it costs no step.
#[inline(always)]
fn settled<T>(r: &T) -> &T {
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
    {
        let mut pointer: *const T = r;
        // SAFETY: an empty template: the register is handed back unchanged and nothing else is
        // touched. Left free to read and write memory, LLVM keeps it in order with the
        // permutation's syscall.
        unsafe {
            core::arch::asm!("/* {0} */", inout(reg) pointer, options(nostack, preserves_flags));
        }
        // SAFETY: `pointer` is `r`'s address, unchanged, borrowed for as long as `r` is.
        unsafe { &*pointer }
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
    core::hint::black_box(r)
}

/// Copies `from`'s 8 capacity lanes to the 8 words at `into`: on ZisK one DMA copy, written as the
/// `csrs` and `addi` pair the toolchain emits for a copy of known length, which the transpiler
/// runs as one `dma_xmemcpy`. LLVM would copy 64 bytes with 8 loads and 8 stores, and a length
/// hidden from it costs a store of the length and the steps that compute it.
///
/// # Safety
///
/// `into` is valid for writes of 8 aligned words that do not overlap `from`.
#[inline(always)]
unsafe fn copy_capacity(into: *mut u64, from: &KeccakState) {
    let source = from.as_ptr().wrapping_add(KECCAK_RATE_WORDS);
    #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
    // SAFETY: the caller's; the source is `from`'s last 8 lanes, 8-aligned. The pair only copies
    // 64 bytes from `source` to `into`.
    unsafe {
        core::arch::asm!(
            "csrs 0x813, {source}",
            "addi x0, {into}, 64",
            source = in(reg) source,
            into = in(reg) into,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
    // SAFETY: the caller's; the source is `from`'s last 8 lanes.
    unsafe {
        core::ptr::copy_nonoverlapping(source, into, 25 - KECCAK_RATE_WORDS);
    }
}

/// The state `from` becomes once `block` is absorbed, written into `into`: the rate lanes XORed
/// ([`absorb_rate`]), the 8 capacity lanes copied ([`copy_capacity`]). `from` stays as it was,
/// so a state kept for resuming is never copied out.
#[inline(always)]
fn absorb_into(into: &mut KeccakState, from: &KeccakState, block: &[u8; KECCAK_RATE]) {
    absorb_rate(into, from, block);
    // SAFETY: `into`'s last 8 lanes are 8 writable aligned words, apart from `from`, which a
    // shared borrow cannot alias.
    unsafe { copy_capacity(into.as_mut_ptr().wrapping_add(KECCAK_RATE_WORDS), from) };
}

/// `state`'s 25 lanes, to be written one by one.
#[inline(always)]
fn lanes(state: &mut MaybeUninit<KeccakState>) -> &mut [MaybeUninit<u64>; 25] {
    // SAFETY: `MaybeUninit<[u64; 25]>` and `[MaybeUninit<u64>; 25]` have the same layout, and any
    // contents, initialized or not, are valid for the latter.
    unsafe { &mut *state.as_mut_ptr().cast::<[MaybeUninit<u64>; 25]>() }
}

/// `state`, whose rate lanes are written, with its capacity lanes copied from `from`
/// ([`copy_capacity`]), now a whole state: written in place, so that it is never moved.
///
/// # Safety
///
/// Every rate lane of `state` is written.
#[inline(always)]
unsafe fn with_capacity<'s>(
    state: &'s mut MaybeUninit<KeccakState>,
    from: &KeccakState,
) -> &'s mut KeccakState {
    // SAFETY: lanes 17 to 24 of `state` are 8 writable aligned words, apart from `from`, which a
    // shared borrow cannot alias.
    unsafe {
        copy_capacity(
            state
                .as_mut_ptr()
                .cast::<u64>()
                .wrapping_add(KECCAK_RATE_WORDS),
            from,
        );
    }
    // SAFETY: the caller wrote the rate lanes, and the copy the capacity lanes.
    unsafe { state.assume_init_mut() }
}

/// [`absorb_into`] into a state not yet written: the state `from` becomes once `block` is
/// absorbed, with every lane written once, so it is neither zeroed first nor a copy of `from`.
#[inline(always)]
fn absorb_into_new<'s>(
    state: &'s mut MaybeUninit<KeccakState>,
    from: &KeccakState,
    block: &[u8; KECCAK_RATE],
) -> &'s mut KeccakState {
    for (at, ((lane, previous), word)) in lanes(state)
        .iter_mut()
        .zip(from)
        .zip(block.as_chunks::<8>().0)
        .enumerate()
    {
        lane.write(previous ^ u64::from_le_bytes(*word));
        if at % 4 == 3 {
            fence();
        }
    }
    // SAFETY: the loop wrote the 17 rate lanes, one for each of the block's words.
    unsafe { with_capacity(state, from) }
}

/// The tail of a 532-byte message after its three whole blocks. A trie's full branch is 532 bytes
/// (16 references and the empty value), the message the witness index keeps states for and the
/// post-state resumes, so its padded tail is XORed in word by word ([`absorb_branch_tail_new`],
/// [`xor_branch_tail`]) instead of being built as a block: no zeroing, no copy of the tail and no
/// byte writes. Its 15 whole words go in as they are, then its last 4 bytes with keccak's first
/// padding byte 0x01 after them, and the last lane takes the final 0x80.
const BRANCH_TAIL: usize = 532 % KECCAK_RATE;

/// A [`BRANCH_TAIL`]-byte tail's 15 whole words and the word of its last 4 bytes and 0x01.
#[inline(always)]
fn branch_tail_words(tail: &[u8; BRANCH_TAIL]) -> (&[[u8; 8]], u64) {
    const { assert!(BRANCH_TAIL / 8 == 15 && BRANCH_TAIL % 8 == 4) };
    let (words, last) = tail.as_chunks::<8>();
    let last = last
        .first_chunk::<4>()
        .map_or(0, |bytes| u32::from_le_bytes(*bytes));
    (words, u64::from(last) | 1 << 32)
}

/// The state `from` becomes once a [`BRANCH_TAIL`]-byte `tail` is absorbed padded, written into a
/// state not yet written ([`absorb_into_new`]).
#[inline(always)]
fn absorb_branch_tail_new<'s>(
    state: &'s mut MaybeUninit<KeccakState>,
    from: &KeccakState,
    tail: &[u8; BRANCH_TAIL],
) -> &'s mut KeccakState {
    let (words, last) = branch_tail_words(tail);
    let lanes = lanes(state);
    for (at, ((lane, previous), word)) in lanes.iter_mut().zip(from).zip(words).enumerate() {
        lane.write(previous ^ u64::from_le_bytes(*word));
        if at % 4 == 3 {
            fence();
        }
    }
    lanes[BRANCH_TAIL / 8].write(from[BRANCH_TAIL / 8] ^ last);
    lanes[KECCAK_RATE_WORDS - 1].write(from[KECCAK_RATE_WORDS - 1] ^ (0x80 << 56));
    // SAFETY: the loop wrote lanes 0 to 14 and the two writes after it lanes 15 and 16.
    unsafe { with_capacity(state, from) }
}

/// A [`BRANCH_TAIL`]-byte `tail` padded and XORed into `state`, four lanes at a time.
#[inline(always)]
fn xor_branch_tail(state: &mut KeccakState, tail: &[u8; BRANCH_TAIL]) {
    let (words, last) = branch_tail_words(tail);
    for (at, (lane, word)) in state.iter_mut().zip(words).enumerate() {
        *lane ^= u64::from_le_bytes(*word);
        if at % 4 == 3 {
            fence();
        }
    }
    state[BRANCH_TAIL / 8] ^= last;
    state[KECCAK_RATE_WORDS - 1] ^= 0x80 << 56;
}

/// `tail`, the bytes after a message's last whole block, padded to a block: keccak's 0x01 after
/// them, zeros, and 0x80 in the last byte (one byte 0x81 for a 135-byte tail).
#[inline(always)]
fn padded(tail: &[u8]) -> AlignedBlock {
    let mut block = AlignedBlock([0; KECCAK_RATE]);
    if let Some(slot) = block.0.get_mut(..tail.len()) {
        slot.copy_from_slice(tail);
    }
    if let Some(byte) = block.0.get_mut(tail.len()) {
        *byte ^= 0x01;
    }
    if let Some(byte) = block.0.last_mut() {
        *byte ^= 0x80;
    }
    block
}

/// The hash a squeeze reads, the state's first 32 bytes, written straight to `out`: one copy,
/// where a hash returned by value and written to `out` after takes a second.
#[inline(always)]
fn squeeze_into<'o>(state: &KeccakState, out: &'o mut MaybeUninit<B256>) -> &'o mut B256 {
    let digest = as_bytes(state)
        .first_chunk::<32>()
        .copied()
        .unwrap_or([0; 32]);
    out.write(B256(digest))
}

/// keccak256 of a message whose leading whole blocks left the sponge in `state`, with `rest` the
/// bytes after them: each whole block of `rest` and then its padded tail, absorbed into a state of
/// the call's own; `state` stays as it was. The first absorption writes that state out of `state`
/// ([`absorb_into_new`], [`absorb_branch_tail_new`]); without a whole block or a
/// [`BRANCH_TAIL`]-byte tail to absorb first, it starts as a copy. Each block is read through
/// [`settled`], after the permutation before it.
pub fn keccak256_resumed_from(
    state: &KeccakState,
    rest: &[u8],
    permute: impl FnMut(&mut KeccakState),
) -> B256 {
    let mut hash = MaybeUninit::uninit();
    *keccak256_resumed_from_into(state, rest, permute, &mut hash)
}

/// [`keccak256_resumed_from`] with the hash written to `out` ([`squeeze_into`]) and returned.
pub fn keccak256_resumed_from_into<'o>(
    state: &KeccakState,
    rest: &[u8],
    mut permute: impl FnMut(&mut KeccakState),
    out: &'o mut MaybeUninit<B256>,
) -> &'o mut B256 {
    let (blocks, tail) = rest.as_chunks::<KECCAK_RATE>();
    let branch_tail = <&[u8; BRANCH_TAIL]>::try_from(tail).ok();
    let mut storage = MaybeUninit::<KeccakState>::uninit();
    let (sponge, later) = match (blocks.split_first(), branch_tail) {
        (Some((first, later)), _) => {
            let sponge = absorb_into_new(&mut storage, state, settled(first));
            permute(sponge);
            (sponge, later)
        }
        (None, Some(tail)) => {
            let sponge = absorb_branch_tail_new(&mut storage, state, settled(tail));
            permute(sponge);
            return squeeze_into(sponge, out);
        }
        (None, None) => (storage.write(*state), blocks),
    };
    for block in later {
        xor_rate(sponge, settled(block));
        permute(sponge);
    }
    match branch_tail {
        Some(tail) => xor_branch_tail(sponge, settled(tail)),
        None => {
            let last = padded(tail);
            xor_rate(sponge, &settled(&last).0);
        }
    }
    permute(sponge);
    squeeze_into(sponge, out)
}

/// [`crate::Crypto::keccak256_keeping`] over `permute`, the keccak-f[1600] permutation over 25
/// lanes. Each kept state is built in its own slot and permuted there: the first block copied
/// into a zero state, each later one absorbed out of the slot before it ([`absorb_into`]). The blocks
/// past the kept states and the padded tail go to a state of the call's own.
pub fn keccak256_keeping(
    data: &[u8],
    kept: &mut [KeccakState],
    permute: impl FnMut(&mut KeccakState),
) -> (B256, usize) {
    let mut hash = MaybeUninit::uninit();
    let (hash, count) = keccak256_keeping_into(data, kept, permute, &mut hash);
    (*hash, count)
}

/// [`keccak256_keeping`] with the hash written to `out` ([`squeeze_into`]): returns it and how
/// many states it kept.
pub fn keccak256_keeping_into<'o>(
    data: &[u8],
    kept: &mut [KeccakState],
    mut permute: impl FnMut(&mut KeccakState),
    out: &'o mut MaybeUninit<B256>,
) -> (&'o mut B256, usize) {
    let (blocks, _) = data.as_chunks::<KECCAK_RATE>();
    let count = blocks.len().min(kept.len());
    let (Some(first_block), Some(first)) = (blocks.first(), kept.first_mut()) else {
        return (keccak256_into(data, permute, out), 0);
    };
    if let Some(rate) = as_bytes_mut(first).get_mut(..KECCAK_RATE) {
        rate.copy_from_slice(first_block);
    }
    if let Some(capacity) = first.get_mut(KECCAK_RATE_WORDS..) {
        capacity.fill(0);
    }
    permute(first);
    for at in 1..count {
        let (done, rest) = kept.split_at_mut(at);
        let (Some(previous), Some(next), Some(block)) =
            (done.last(), rest.first_mut(), blocks.get(at))
        else {
            break;
        };
        // Read after the permutation before it, as in `keccak256_resumed_from`.
        absorb_into(next, previous, settled(block));
        permute(next);
    }
    let (Some(last), Some(rest)) = (kept.get(count - 1), data.get(count * KECCAK_RATE..)) else {
        return (keccak256_into(data, permute, out), 0);
    };
    (keccak256_resumed_from_into(last, rest, permute, out), count)
}

/// The state `kept` holds after `original`'s first `blocks` whole blocks, when it holds one:
/// `blocks` from 1 to `kept.len()`, and `original` that long.
pub fn state_after<'k>(
    original: &[u8],
    blocks: usize,
    kept: &'k [KeccakState],
) -> Option<&'k KeccakState> {
    if original.len() < blocks.checked_mul(KECCAK_RATE)? {
        return None;
    }
    kept.get(blocks.checked_sub(1)?)
}

/// How many leading whole 136-byte blocks `data` and `original` share, at most `max`: compared
/// block by block (a `memcmp` each on ZisK) up to the first that differs.
pub fn shared_blocks(data: &[u8], original: &[u8], max: usize) -> usize {
    data.as_chunks::<KECCAK_RATE>()
        .0
        .iter()
        .zip(original.as_chunks::<KECCAK_RATE>().0)
        .take(max)
        .take_while(|(block, kept)| block == kept)
        .count()
}

/// [`crate::Crypto::keccak256_resumed`] over `permute`: resumed from `kept[k - 1]` over `data`'s
/// bytes after its first `k` blocks, where `k` is [`shared_blocks`] of `data` and `original`
/// within `kept`; hashed whole when `k` is 0.
pub fn keccak256_resumed(
    data: &[u8],
    original: &[u8],
    kept: &[KeccakState],
    permute: impl FnMut(&mut KeccakState),
) -> B256 {
    let shared = shared_blocks(data, original, kept.len());
    match (
        shared.checked_sub(1).and_then(|last| kept.get(last)),
        data.get(shared * KECCAK_RATE..),
    ) {
        (Some(state), Some(rest)) => keccak256_resumed_from(state, rest, permute),
        _ => keccak256(data, permute),
    }
}

/// `sha256(concat(parts))`, with `compress` the SHA-256 compression of one block. Its state is
/// the eight 32-bit hash words packed two to a little-endian word, `H0 | H1 << 32` first, and
/// its block the 64 message bytes read as little-endian words: the memory layout ziskos's
/// `syscall_sha256_f` takes.
pub fn sha256_parts(parts: &[&[u8]], mut compress: impl FnMut(&mut [u64; 4], &[u64; 8])) -> B256 {
    let mut state = [0u64; 4];
    for (word, pair) in state.iter_mut().zip(SHA256_INIT.as_chunks::<2>().0) {
        *word = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
    }
    let mut feed = |state: &mut [u64; 4], block: &[u8; SHA256_BLOCK]| {
        let mut words = [0u64; 8];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        compress(state, &words);
    };
    let mut pending = Pending::<SHA256_BLOCK>::new();
    let mut length = 0u64;
    for part in parts {
        length = length.wrapping_add(part.len() as u64);
        pending.absorb(part, |block| feed(&mut state, block));
    }
    let filled = pending.filled;
    let last = pending.tail();
    if let Some(byte) = last.get_mut(filled) {
        *byte = 0x80;
    }
    // The bit length takes the last 8 bytes; with fewer than 9 free it gets a block of its own.
    if filled + 9 > SHA256_BLOCK {
        feed(&mut state, last);
        last.fill(0);
    }
    if let Some(slot) = last.get_mut(SHA256_BLOCK - 8..) {
        slot.copy_from_slice(&length.wrapping_mul(8).to_be_bytes());
    }
    feed(&mut state, last);
    let mut hash = B256::ZERO;
    for (index, bytes) in hash.0.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let word = state
            .get(index / 2)
            .map_or(0, |word| word >> (32 * (index % 2)));
        *bytes = (word as u32).to_be_bytes();
    }
    hash
}

/// What [`sha256_pair`] reads besides its block: SHA-256's initial state in [`sha256_parts`]'s
/// layout, and the padding block of a 64-byte message. A caller hashing many pairs keeps a
/// reference in its own struct and passes that: on ZisK a constant's address takes an `auipc`
/// and an `addi` whose low part, and so ZisK's op for it, changes with where the code and the
/// data land, while a field is one load from a register on every build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sha256PairConstants {
    init: [u64; 4],
    /// 0x80, zeros, and the message's bit length (512) big-endian in the last 8 bytes.
    padding: [u64; 8],
}

impl Sha256PairConstants {
    pub const NEW: Self = {
        let mut init = [0u64; 4];
        let mut word = 0;
        while word < 4 {
            init[word] = SHA256_INIT[2 * word] as u64 | (SHA256_INIT[2 * word + 1] as u64) << 32;
            word += 1;
        }
        Self {
            init,
            padding: [0x80, 0, 0, 0, 0, 0, 0, 0x0002_0000_0000_0000],
        }
    };
}

/// [`crate::Crypto::sha256_pair`] with `compress` the SHA-256 compression in
/// [`sha256_parts`]'s layout: a 64-byte message is its block and then a padding block that is
/// always the same, so the hash is two compressions from the initial state with no buffer.
pub fn sha256_pair(
    block: &[u64; 8],
    constants: &Sha256PairConstants,
    mut compress: impl FnMut(&mut [u64; 4], &[u64; 8]),
) -> [u64; 4] {
    let mut state = constants.init;
    compress(&mut state, block);
    compress(&mut state, &constants.padding);
    // Each word holds H(2i) | H(2i+1) << 32; the digest is the hash words big-endian.
    state.map(|word| word.swap_bytes().rotate_left(32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Crypto;
    use crate::host::HostCrypto;

    /// SHA-256 compression through the `sha2` crate, in the layout `sha256_parts` uses.
    fn compress(state: &mut [u64; 4], block: &[u64; 8]) {
        let mut words = [0u32; 8];
        for (pair, word) in words.as_chunks_mut::<2>().0.iter_mut().zip(state.iter()) {
            *pair = [*word as u32, (*word >> 32) as u32];
        }
        let mut bytes = [0u8; 64];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(block) {
            *chunk = word.to_le_bytes();
        }
        sha2::block_api::compress256(&mut words, &[bytes]);
        for (word, pair) in state.iter_mut().zip(words.as_chunks::<2>().0) {
            *word = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
        }
    }

    fn data(length: usize) -> Vec<u8> {
        (0..length).map(|i| (i * 131 + 17) as u8).collect()
    }

    /// Splits `bytes` at `cuts` (sorted offsets).
    fn split<'a>(bytes: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
        let mut parts = Vec::new();
        let mut start = 0;
        for &cut in cuts {
            parts.push(&bytes[start..cut]);
            start = cut;
        }
        parts.push(&bytes[start..]);
        parts
    }

    /// `bytes` copied into `buffer` so that they start `offset` bytes past an 8-aligned address.
    fn at_offset<'a>(buffer: &'a mut Vec<u64>, bytes: &[u8], offset: usize) -> &'a [u8] {
        buffer.clear();
        buffer.resize((offset + bytes.len()).div_ceil(8) + 1, 0);
        let all = as_bytes_mut(buffer);
        all[offset..offset + bytes.len()].copy_from_slice(bytes);
        &all[offset..offset + bytes.len()]
    }

    /// The states ziskos's `keccak256` hands to keccak-f for `bytes`: each 136-byte block
    /// XORed into the state, the last one zero-padded with 0x01 after the message and 0x80 in
    /// its last byte.
    fn zisklib_permutation_inputs(bytes: &[u8]) -> Vec<[u64; 25]> {
        let mut padded = bytes.to_vec();
        padded.push(0x01);
        padded.resize(padded.len().next_multiple_of(KECCAK_RATE), 0);
        *padded.last_mut().unwrap() ^= 0x80;
        let mut state = [0u64; 25];
        let mut inputs = Vec::new();
        for block in padded.as_chunks::<KECCAK_RATE>().0 {
            xor_block(&mut state, block);
            inputs.push(state);
            tiny_keccak::keccakf(&mut state);
        }
        inputs
    }

    /// A seeded splitmix64 stream.
    fn splitmix(mut state: u64) -> impl FnMut() -> u64 {
        move || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
    }

    #[test]
    fn keccak256_equals_the_one_shot_hash_at_every_length_and_alignment() {
        let mut buffer = Vec::new();
        for length in (0..=700).chain([1000, 4096]) {
            let bytes = data(length);
            let expected = HostCrypto.keccak256(&bytes);
            for offset in 0..8 {
                let placed = at_offset(&mut buffer, &bytes, offset);
                assert_eq!(
                    keccak256(placed, tiny_keccak::keccakf),
                    expected,
                    "{length} bytes at offset {offset}"
                );
            }
        }
    }

    #[test]
    fn keccak_parts_equal_the_one_shot_hash_split_at_rate_boundaries_at_every_alignment() {
        let boundaries = [0usize, 1, 135, 136, 137, 271, 272, 273];
        let (mut first, mut second, mut third) = (Vec::new(), Vec::new(), Vec::new());
        for total in boundaries.into_iter().chain([408, 409, 544]) {
            let bytes = data(total);
            let expected = HostCrypto.keccak256(&bytes);
            let cuts = || boundaries.into_iter().filter(move |cut| *cut <= total);
            for cut in cuts() {
                for later in cuts().filter(|later| *later >= cut) {
                    for offset in 0..8 {
                        let parts = [
                            at_offset(&mut first, &bytes[..cut], offset),
                            at_offset(&mut second, &bytes[cut..later], (offset + 3) % 8),
                            at_offset(&mut third, &bytes[later..], (offset + 5) % 8),
                        ];
                        assert_eq!(
                            keccak256_parts(&parts, tiny_keccak::keccakf),
                            expected,
                            "{total} bytes cut at {cut} and {later}, first part at {offset}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn keccak_sponges_agree_with_the_host_arm_on_random_inputs() {
        let mut next = splitmix(0x6b65_6363_616b);
        let mut whole = Vec::new();
        let mut buffers: Vec<Vec<u64>> = (0..5).map(|_| Vec::new()).collect();
        for _ in 0..3000 {
            let length = (next() % 1500) as usize;
            let bytes: Vec<u8> = (0..length).map(|_| next() as u8).collect();
            let expected = HostCrypto.keccak256(&bytes);
            let mut cuts: Vec<usize> = (0..next() % 5)
                .map(|_| (next() as usize) % (length + 1))
                .collect();
            cuts.sort_unstable();
            let pieces = split(&bytes, &cuts);
            let parts: Vec<&[u8]> = buffers
                .iter_mut()
                .zip(&pieces)
                .map(|(buffer, piece)| at_offset(buffer, piece, (next() % 8) as usize))
                .collect();
            assert_eq!(keccak256_parts(&parts, tiny_keccak::keccakf), expected);
            let placed = at_offset(&mut whole, &bytes, (next() % 8) as usize);
            assert_eq!(keccak256(placed, tiny_keccak::keccakf), expected);
        }
    }

    #[test]
    fn keccak_sponges_permute_the_states_zisklib_keccak256_permutes() {
        let mut buffer = Vec::new();
        for length in [
            0usize, 1, 7, 8, 9, 127, 128, 135, 136, 137, 271, 272, 273, 1000,
        ] {
            let bytes = data(length);
            let expected = zisklib_permutation_inputs(&bytes);
            for offset in [0, 1, 4] {
                let placed = at_offset(&mut buffer, &bytes, offset);
                let mut inputs = Vec::new();
                keccak256(placed, |state| {
                    inputs.push(*state);
                    tiny_keccak::keccakf(state);
                });
                assert_eq!(inputs, expected, "keccak256 of {length} bytes at {offset}");
                let mut inputs = Vec::new();
                keccak256_parts(&split(placed, &[length / 3]), |state| {
                    inputs.push(*state);
                    tiny_keccak::keccakf(state);
                });
                assert_eq!(
                    inputs, expected,
                    "keccak256_parts of {length} bytes at {offset}"
                );
            }
        }
    }

    /// The sponge states after each whole block of `bytes`: keccak-f applied to each of
    /// [`zisklib_permutation_inputs`] but the last.
    fn states_after_blocks(bytes: &[u8]) -> Vec<KeccakState> {
        let mut inputs = zisklib_permutation_inputs(bytes);
        inputs.pop();
        inputs
            .into_iter()
            .map(|mut state| {
                tiny_keccak::keccakf(&mut state);
                state
            })
            .collect()
    }

    const KEEPING_LENGTHS: [usize; 21] = [
        0, 1, 124, 135, 136, 137, 260, 271, 272, 273, 396, 407, 408, 409, 531, 532, 533, 544, 668,
        700, 1000,
    ];

    #[test]
    fn keeping_hashes_as_the_one_shot_hash_and_keeps_the_states_after_each_block() {
        let mut buffer = Vec::new();
        for length in KEEPING_LENGTHS {
            let bytes = data(length);
            let expected = HostCrypto.keccak256(&bytes);
            let states = states_after_blocks(&bytes);
            for slots in 0..=5 {
                for offset in 0..8 {
                    let placed = at_offset(&mut buffer, &bytes, offset);
                    let mut kept = vec![[0xa5u64; 25]; slots];
                    let (hash, count) = keccak256_keeping(placed, &mut kept, tiny_keccak::keccakf);
                    assert_eq!(hash, expected, "{length} bytes, {slots} slots, at {offset}");
                    assert_eq!(count, (length / KECCAK_RATE).min(slots));
                    assert_eq!(
                        kept[..count],
                        states[..count],
                        "{length} bytes, {slots} slots"
                    );
                    // Slots past the count are left as they were.
                    assert!(kept[count..].iter().all(|state| *state == [0xa5u64; 25]));
                }
            }
        }
    }

    #[test]
    fn keeping_permutes_as_often_as_the_one_shot_sponge() {
        for length in KEEPING_LENGTHS {
            let bytes = data(length);
            let mut kept = [[0u64; 25]; 3];
            let mut permutations = 0;
            keccak256_keeping(&bytes, &mut kept, |state| {
                permutations += 1;
                tiny_keccak::keccakf(state);
            });
            assert_eq!(permutations, length / KECCAK_RATE + 1, "{length} bytes");
        }
    }

    /// `original` with byte `at` flipped, and its length changed by `grow` bytes at the end.
    fn edited(original: &[u8], at: Option<usize>, grow: isize) -> Vec<u8> {
        let mut bytes = original.to_vec();
        if let Some(at) = at {
            bytes[at] ^= 0x5a;
        }
        match grow {
            0 => {}
            grow if grow > 0 => bytes.extend((0..grow).map(|i| i as u8)),
            grow => bytes.truncate(bytes.len().saturating_sub(grow.unsigned_abs())),
        }
        bytes
    }

    #[test]
    fn a_resumed_hash_is_the_one_shot_hash_of_the_edited_message() {
        let mut buffer = Vec::new();
        for length in [136usize, 272, 408, 409, 532, 544, 700] {
            let original = data(length);
            let mut kept = vec![[0u64; 25]; 3];
            let (_, count) = keccak256_keeping(&original, &mut kept, tiny_keccak::keccakf);
            let kept = &kept[..count];
            let edits = (0..length)
                .filter(|at| at % 17 == 0 || at % KECCAK_RATE < 2 || at % KECCAK_RATE > 133)
                .map(Some)
                .chain([None]);
            for at in edits {
                for grow in [0isize, 1, -1, 136, -136, -(length as isize)] {
                    let bytes = edited(&original, at, grow);
                    let expected = HostCrypto.keccak256(&bytes);
                    for offset in [0, 3] {
                        let placed = at_offset(&mut buffer, &bytes, offset);
                        let mut permutations = 0;
                        let hash = keccak256_resumed(placed, &original, kept, |state| {
                            permutations += 1;
                            tiny_keccak::keccakf(state);
                        });
                        assert_eq!(
                            hash, expected,
                            "{length} bytes edited at {at:?}, grown {grow}"
                        );
                        let shared = shared_blocks(&bytes, &original, kept.len());
                        assert_eq!(
                            permutations,
                            bytes.len() / KECCAK_RATE + 1 - shared,
                            "{length} bytes edited at {at:?}, grown {grow}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shared_blocks_stop_at_the_first_difference_the_bound_and_the_shorter_message() {
        let original = data(532);
        assert_eq!(shared_blocks(&original, &original, 3), 3);
        assert_eq!(shared_blocks(&original, &original, 2), 2);
        assert_eq!(shared_blocks(&original, &original, 9), 3);
        assert_eq!(shared_blocks(&original, &original, 0), 0);
        for (at, shared) in [(0, 0), (135, 0), (136, 1), (300, 2), (408, 3), (531, 3)] {
            assert_eq!(
                shared_blocks(&edited(&original, Some(at), 0), &original, 3),
                shared
            );
        }
        assert_eq!(shared_blocks(&original[..271], &original, 3), 1);
        assert_eq!(shared_blocks(&original, &original[..300], 3), 2);
        assert_eq!(shared_blocks(&[], &original, 3), 0);
    }

    #[test]
    fn a_resume_from_the_state_after_any_prefix_hashes_the_whole_message() {
        // Rests of every length up to three blocks past a [`BRANCH_TAIL`]-byte tail, each at every
        // alignment and after 1 to 3 whole blocks, against the one-shot hash and the permutation
        // inputs ziskos's `keccak256` makes.
        let mut buffer = Vec::new();
        for length in (KECCAK_RATE..=4 * KECCAK_RATE + BRANCH_TAIL).filter(|length| {
            let tail = length % KECCAK_RATE;
            !(3..=132).contains(&tail)
                || tail.is_multiple_of(13)
                || tail == BRANCH_TAIL
                || tail == 128
        }) {
            let bytes = data(length);
            let expected = HostCrypto.keccak256(&bytes);
            let inputs = zisklib_permutation_inputs(&bytes);
            let states = states_after_blocks(&bytes);
            for prefix in 1..=(length / KECCAK_RATE).min(3) {
                for offset in 0..8 {
                    let rest = at_offset(&mut buffer, &bytes[prefix * KECCAK_RATE..], offset);
                    let mut permuted = Vec::new();
                    let hash = keccak256_resumed_from(&states[prefix - 1], rest, |state| {
                        permuted.push(*state);
                        tiny_keccak::keccakf(state);
                    });
                    assert_eq!(
                        hash, expected,
                        "{length} bytes after {prefix} blocks at {offset}"
                    );
                    assert_eq!(
                        permuted,
                        inputs[prefix..],
                        "{length} bytes after {prefix} blocks at {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn keeping_and_resuming_agree_with_the_host_arm_on_random_messages() {
        let mut next = splitmix(0x006b_6565_7069_6e67);
        let mut buffer = Vec::new();
        let mut edited_buffer = Vec::new();
        let lengths = [
            135usize,
            136,
            137,
            271,
            272,
            273,
            BRANCH_TAIL + 3 * KECCAK_RATE,
        ];
        for round in 0..4000 {
            let length = match lengths.get(round % 16) {
                Some(length) => *length,
                None => (next() % 1200) as usize,
            };
            let bytes: Vec<u8> = (0..length).map(|_| next() as u8).collect();
            let expected = HostCrypto.keccak256(&bytes);
            let placed = at_offset(&mut buffer, &bytes, (next() % 8) as usize);
            let mut kept = vec![[0u64; 25]; (next() % 5) as usize];
            let (hash, count) = keccak256_keeping(placed, &mut kept, tiny_keccak::keccakf);
            assert_eq!(
                hash,
                expected,
                "{length} bytes kept in {} slots",
                kept.len()
            );
            assert_eq!(count, (length / KECCAK_RATE).min(kept.len()));
            assert_eq!(kept[..count], states_after_blocks(&bytes)[..count]);
            // An edit at a random byte, if any, and a resume from the states kept.
            let mut changed = bytes.clone();
            if let Some(byte) = (length > 0)
                .then(|| (next() as usize) % length)
                .and_then(|at| changed.get_mut(at))
            {
                *byte ^= 1 + (next() % 255) as u8;
            }
            let placed = at_offset(&mut edited_buffer, &changed, (next() % 8) as usize);
            assert_eq!(
                keccak256_resumed(placed, &bytes, &kept[..count], tiny_keccak::keccakf),
                HostCrypto.keccak256(&changed),
                "{length} bytes edited, {count} states kept"
            );
        }
    }

    #[test]
    fn a_resume_after_known_blocks_hashes_the_original_prefix_and_the_rest() {
        let mut next = splitmix(0x0061_6674_6572);
        let mut buffer = Vec::new();
        for _ in 0..2000 {
            let original: Vec<u8> = (0..532).map(|_| next() as u8).collect();
            let mut kept = [[0u64; 25]; 3];
            keccak256_keeping(&original, &mut kept, tiny_keccak::keccakf);
            let blocks = 1 + (next() % 3) as usize;
            let rest_len = match next() % 4 {
                0 => 532 - blocks * KECCAK_RATE,
                _ => (next() % 700) as usize,
            };
            let rest: Vec<u8> = (0..rest_len).map(|_| next() as u8).collect();
            let mut whole = original[..blocks * KECCAK_RATE].to_vec();
            whole.extend_from_slice(&rest);
            let expected = HostCrypto.keccak256(&whole);
            let placed = at_offset(&mut buffer, &rest, (next() % 8) as usize);
            assert_eq!(
                HostCrypto.keccak256_resumed_after(&original, blocks, placed, &kept),
                expected,
                "{blocks} blocks, {rest_len} bytes after"
            );
            // Fewer states than blocks, or an original too short: the two parts are hashed.
            assert_eq!(
                HostCrypto.keccak256_resumed_after(&original, blocks, placed, &kept[..blocks - 1]),
                expected
            );
            assert_eq!(
                HostCrypto.keccak256_resumed_after(
                    &original[..blocks * KECCAK_RATE - 1],
                    blocks,
                    placed,
                    &kept
                ),
                HostCrypto.keccak256_parts(&[&original[..blocks * KECCAK_RATE - 1], &rest])
            );
        }
    }

    #[test]
    fn a_resume_from_another_messages_states_hashes_its_blocks() {
        // The states decide the hash: kept for other bytes, a resume hashes those bytes' prefix.
        // Callers pass the states kept for `original`, which the compare then guards.
        let original = data(532);
        let other: Vec<u8> = original.iter().map(|byte| byte ^ 1).collect();
        let mut kept = [[0u64; 25]; 3];
        keccak256_keeping(&other, &mut kept, tiny_keccak::keccakf);
        let wrong = keccak256_resumed(&original, &original, &kept, tiny_keccak::keccakf);
        assert_ne!(wrong, HostCrypto.keccak256(&original));
        let mut spliced = other[..3 * KECCAK_RATE].to_vec();
        spliced.extend_from_slice(&original[3 * KECCAK_RATE..]);
        assert_eq!(wrong, HostCrypto.keccak256(&spliced));
    }

    #[test]
    fn parts_equal_the_one_shot_hash_at_every_length_and_split() {
        for length in (0..=300).chain([408, 409, 1000, 4096]) {
            let bytes = data(length);
            let keccak = HostCrypto.keccak256(&bytes);
            let sha = HostCrypto.sha256(&bytes);
            assert_eq!(keccak256_parts(&[&bytes], tiny_keccak::keccakf), keccak);
            assert_eq!(sha256_parts(&[&bytes], compress), sha);
            // One cut anywhere, and an empty part at the start, the cut and the end.
            for cut in 0..=length.min(300) {
                let parts = split(&bytes, &[cut]);
                assert_eq!(keccak256_parts(&parts, tiny_keccak::keccakf), keccak);
                assert_eq!(sha256_parts(&parts, compress), sha);
                let padded = [&[][..], parts[0], &[][..], parts[1], &[][..]];
                assert_eq!(keccak256_parts(&padded, tiny_keccak::keccakf), keccak);
                assert_eq!(sha256_parts(&padded, compress), sha);
            }
        }
    }

    #[test]
    fn parts_equal_the_one_shot_hash_on_many_small_parts() {
        let bytes = data(1000);
        let cuts: Vec<usize> = (1..1000).filter(|i| i % 7 == 0 || i % 13 == 0).collect();
        let parts = split(&bytes, &cuts);
        assert_eq!(
            keccak256_parts(&parts, tiny_keccak::keccakf),
            HostCrypto.keccak256(&bytes)
        );
        assert_eq!(sha256_parts(&parts, compress), HostCrypto.sha256(&bytes));
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(
            keccak256_parts(&singles, tiny_keccak::keccakf),
            HostCrypto.keccak256(&bytes)
        );
        assert_eq!(sha256_parts(&singles, compress), HostCrypto.sha256(&bytes));
        assert_eq!(
            keccak256_parts(&[], tiny_keccak::keccakf),
            crate::KECCAK_EMPTY
        );
        assert_eq!(sha256_parts(&[], compress), HostCrypto.sha256(&[]));
    }

    #[test]
    fn the_pair_constants_pack_the_initial_hash_two_words_to_one() {
        let constants = Sha256PairConstants::NEW;
        assert_eq!(
            constants.init,
            [
                0xbb67ae85_6a09e667,
                0xa54ff53a_3c6ef372,
                0x9b05688c_510e527f,
                0x5be0cd19_1f83d9ab,
            ]
        );
        assert_eq!(
            constants.padding,
            [0x80, 0, 0, 0, 0, 0, 0, 512u64.swap_bytes()]
        );
    }

    #[test]
    fn a_pair_hashes_as_its_64_bytes() {
        let mut next = splitmix(64);
        for case in 0..2_000 {
            let block: [u64; 8] = match case {
                0 => [0; 8],
                1 => [u64::MAX; 8],
                _ => core::array::from_fn(|_| next()),
            };
            let mut bytes = [0u8; 64];
            for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(&block) {
                *chunk = word.to_le_bytes();
            }
            let expected = HostCrypto.sha256(&bytes);
            let digest = sha256_pair(&block, &Sha256PairConstants::NEW, compress);
            let mut got = B256::ZERO;
            for (chunk, word) in got.0.as_chunks_mut::<8>().0.iter_mut().zip(&digest) {
                *chunk = word.to_le_bytes();
            }
            assert_eq!(got, expected, "case {case}");
            assert_eq!(
                HostCrypto.sha256_pair(&block, &Sha256PairConstants::NEW),
                digest,
                "case {case}"
            );
        }
    }

    #[test]
    fn host_parts_equal_the_one_shot_hash() {
        for length in [0usize, 1, 63, 64, 65, 135, 136, 137, 1000] {
            let bytes = data(length);
            for cut in [0, length / 3, length / 2, length] {
                let parts = split(&bytes, &[cut]);
                assert_eq!(
                    HostCrypto.keccak256_parts(&parts),
                    HostCrypto.keccak256(&bytes)
                );
                assert_eq!(HostCrypto.sha256_parts(&parts), HostCrypto.sha256(&bytes));
            }
        }
    }

    // Miri-sized versions of the tests above, against the same oracle (`HostCrypto`, over
    // tiny-keccak's one-shot `Keccak`), on the lengths and offsets where the `unsafe` code
    // (`as_bytes`/`as_bytes_mut`, `lanes`, `with_capacity`, `copy_capacity`) and the aligned
    // and misaligned block paths change behaviour. .github/scripts/miri.sh runs them
    // (`parts::tests::miri_`) under Stacked and Tree Borrows; the exhaustive tests above take
    // hours under Miri.

    /// Rest lengths around the 136-byte rate: empty, one byte, a block less or more one byte,
    /// a whole block, two blocks less one byte, two blocks, and a [`BRANCH_TAIL`]-byte tail
    /// (the resumed hash's second first-absorption path).
    const MIRI_RESTS: [usize; 8] = [0, 1, 135, 136, 137, BRANCH_TAIL, 271, 272];

    #[test]
    fn miri_one_shot_and_parts_at_the_rate_boundary_and_every_offset() {
        let (mut whole, mut first, mut second) = (Vec::new(), Vec::new(), Vec::new());
        for length in [0usize, 1, 135, 136, 137, 272, 273] {
            let bytes = data(length);
            let expected = HostCrypto.keccak256(&bytes);
            for offset in 0..8 {
                let placed = at_offset(&mut whole, &bytes, offset);
                assert_eq!(
                    keccak256(placed, tiny_keccak::keccakf),
                    expected,
                    "{length} bytes at offset {offset}"
                );
                // Two parts cut so that the first stops short of, reaches or straddles the
                // rate, each misaligned differently.
                for cut in [0usize, 1, 135, 136, 137]
                    .into_iter()
                    .filter(|cut| *cut <= length)
                {
                    let parts = [
                        at_offset(&mut first, &bytes[..cut], offset),
                        at_offset(&mut second, &bytes[cut..], (offset + 3) % 8),
                    ];
                    assert_eq!(
                        keccak256_parts(&parts, tiny_keccak::keccakf),
                        expected,
                        "{length} bytes cut at {cut}, offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn miri_resumed_hashing_at_the_rate_boundary_and_every_offset() {
        let mut buffer = Vec::new();
        // A trie branch's length: three kept states and a BRANCH_TAIL-byte tail.
        let original = data(532);
        let mut kept = [[0u64; 25]; 3];
        let (hash, count) = keccak256_keeping(&original, &mut kept, tiny_keccak::keccakf);
        assert_eq!(hash, HostCrypto.keccak256(&original));
        assert_eq!(count, 3);
        assert_eq!(kept[..], states_after_blocks(&original)[..3]);
        for blocks in 1..=3 {
            for rest_len in MIRI_RESTS {
                let rest: Vec<u8> = data(rest_len + 7).split_off(7);
                let mut whole = original[..blocks * KECCAK_RATE].to_vec();
                whole.extend_from_slice(&rest);
                let expected = HostCrypto.keccak256(&whole);
                for offset in 0..8 {
                    let placed = at_offset(&mut buffer, &rest, offset);
                    assert_eq!(
                        keccak256_resumed_from(&kept[blocks - 1], placed, tiny_keccak::keccakf),
                        expected,
                        "{blocks} blocks, then {rest_len} bytes at offset {offset}"
                    );
                }
                // Through `keccak256_resumed`, which finds the shared blocks itself.
                assert_eq!(
                    keccak256_resumed(&whole, &original, &kept, tiny_keccak::keccakf),
                    expected,
                    "{blocks} blocks, then {rest_len} bytes"
                );
            }
        }
    }

    #[test]
    fn miri_keeping_at_the_rate_boundary_and_every_offset() {
        let mut buffer = Vec::new();
        for length in [135usize, 136, 137, 271, 272, 273, 532] {
            let bytes = data(length);
            let expected = HostCrypto.keccak256(&bytes);
            let states = states_after_blocks(&bytes);
            for offset in 0..8 {
                let placed = at_offset(&mut buffer, &bytes, offset);
                // The slots start as garbage: every kept lane must be written.
                let mut kept = [[0xa5u64; 25]; 2];
                let (hash, count) = keccak256_keeping(placed, &mut kept, tiny_keccak::keccakf);
                assert_eq!(hash, expected, "{length} bytes at offset {offset}");
                assert_eq!(count, (length / KECCAK_RATE).min(2));
                assert_eq!(kept[..count], states[..count]);
                assert!(kept[count..].iter().all(|state| *state == [0xa5u64; 25]));
            }
        }
    }
}
