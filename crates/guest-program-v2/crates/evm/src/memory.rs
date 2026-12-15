//! Frame memory (`vm/memory.py`) and its expansion cost (`vm/gas.py:calculate_memory_gas_cost`,
//! `calculate_gas_extend_memory`).
//!
//! The memories of a transaction's frames share one buffer: a frame's memory is the words from
//! its base to the end, its caller's lies below it, and a frame that ends gives its words back
//! by truncation. Only the deepest frame runs, so only it grows, in place. The words a frame
//! gives back are zeroed then, with one fill, and stay zero past the buffer's length, so a
//! growth into them only takes them in: one fill per frame where each growth made one (a DMA
//! call apiece on ZisK). Only a growth past every word the buffer ever zeroed fills, up to its
//! new end, and on ZisK none does: there each buffer is a zeroed allocation, which costs nothing
//! since the heap starts zeroed, so every word of it counts as zeroed. The buffer then holds at
//! most what the live frames' gas paid for at one moment, where a buffer per frame, each kept
//! for the next frame at its depth, would add up what every frame of a block ever paid for, and
//! the allocator never frees. A bare frame reserves what its gas can buy instead
//! ([`Memory::reset`]), so it never reallocates. The buffer is 8-aligned, so a 32-byte access at
//! an aligned offset is four aligned word accesses on ZisK.
//!
//! The buffer is a pool of the block's: its first allocation is the first expansion, and when
//! it must grow past that it takes [`FRAME_POOL_WORDS`] at once, the most a transaction under
//! EIP-7825's cap can hold live, so no transaction's growth leaves a doubling's copy behind.
//! The size is that constant, never a transaction's gas limit or the gas it has left: either
//! would let a ladder of cheap transactions with rising limits leave a buffer per rung, where
//! the heap a block holds must be bounded by its gas, not by how it is cut into transactions.
//! A transaction that needs more, which no transaction under the cap can be (a system
//! call of a crafted system contract, a fork that raises the cap), grows the buffer by doubling
//! as its gas pays for it, and [`frame_pool_fallbacks`] counts each such growth.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::interpreter::{Exception, Halt, Word};

/// Expansions past this many 32-byte words are out of gas. It takes over 2^31 gas to pay for
/// them (`calculate_memory_gas_cost`), and no frame a block runs has that much: a transaction's
/// execution gas is at most `TX_MAX_GAS_LIMIT` (2^24) and a system call's 30,000,000. Only a
/// bare test frame given more gas than that could tell the difference.
pub const MAX_WORDS: u64 = 1 << 20;

const OUT_OF_GAS: Halt = Halt::Exception(Exception::OutOfGas);

/// The most live frame memory a transaction under EIP-7825's 2^24 cap can hold, in words
/// (19,315,584 bytes): its top frame starts from 2^24 less the smallest intrinsic gas a fork
/// charges, Amsterdam's `TX_BASE` of 12,000, frame `d` pays `3w + w^2 / 512` for its `w` words
/// and at least 112 gas for the cheapest call, and its child gets at most 63/64 of what is
/// left. The `frame_pool_` test bounds every transaction by it and builds one within 41 words
/// of it.
pub const FRAME_POOL_WORDS: usize = 603_612;

static FRAME_POOL_FALLBACKS: AtomicU32 = AtomicU32::new(0);

/// How many times a buffer grew past [`FRAME_POOL_WORDS`] since the program started.
pub fn frame_pool_fallbacks() -> u32 {
    FRAME_POOL_FALLBACKS.load(Ordering::Relaxed)
}

#[derive(Default)]
pub struct Memory {
    words: Vec<[u64; 4]>,
    /// The frame's first word; the words below it are its callers' memories.
    base: usize,
    /// Where the zero words past the length end ([`Memory::zeroed`]); on ZisK the capacity.
    #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
    zeroed: usize,
}

impl Memory {
    /// Empties the memory and reserves what `gas` can buy, unless an earlier frame already did.
    pub fn reset(&mut self, gas: u64) {
        zero(&mut self.words);
        self.words.clear();
        self.base = 0;
        // w words cost at least w^2 / 512 gas, so `gas` buys at most sqrt(512 * gas) of them.
        let affordable = (512 * u128::from(gas)).isqrt().min(u128::from(MAX_WORDS)) as usize;
        self.reserve(affordable);
    }

    /// The size in bytes, a multiple of 32.
    pub fn len(&self) -> usize {
        self.words.len().saturating_sub(self.base) * 32
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> &[u8] {
        let frame = self.words.get(self.base..).unwrap_or_default();
        // SAFETY: `[u64; 4]` words are readable as their 32 bytes; u8 has no alignment or
        // validity requirement.
        unsafe { core::slice::from_raw_parts(frame.as_ptr().cast::<u8>(), frame.len() * 32) }
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let frame = self.words.get_mut(self.base..).unwrap_or_default();
        // SAFETY: as in `bytes`, and every byte pattern is a valid u64.
        unsafe {
            core::slice::from_raw_parts_mut(frame.as_mut_ptr().cast::<u8>(), frame.len() * 32)
        }
    }

    /// The gas that grows the memory to cover `end` bytes: `cost(after) - cost(before)` in
    /// whole words, or 0 when it is already that large.
    pub fn expansion_cost(&self, end: u64, gas_per_word: u64) -> Result<u64, Halt> {
        let before = self.words.len().saturating_sub(self.base) as u64;
        let after = end.div_ceil(32);
        if after <= before {
            return Ok(0);
        }
        if after > MAX_WORDS {
            return Err(OUT_OF_GAS);
        }
        Ok(words_cost(after, gas_per_word) - words_cost(before, gas_per_word))
    }

    /// Grows the memory to cover `end` bytes, whose new words are zero. Callers charge
    /// [`Memory::expansion_cost`] first, which bounds `end`. Out of line: inlined into the
    /// interpreter's dispatch loop, the pool check takes registers the loop keeps its stack
    /// bounds in, which it then reloads from memory on every push.
    #[inline(never)]
    pub fn grow(&mut self, end: u64) {
        let after = self
            .base
            .saturating_add(end.div_ceil(32).min(MAX_WORDS) as usize);
        if after > self.words.len() {
            if after > self.words.capacity() {
                self.make_room(after);
            }
            // `make_room` leaves room for `after`; were it ever not to, this does.
            self.reserve(after);
            // SAFETY: `after` words are within the capacity.
            unsafe { self.take(after) };
        }
    }

    /// [`Memory::expansion_cost`] with the length that covers `end` bytes, the words counted
    /// once: what a threaded grow handler charges and then takes with [`Memory::take_within`].
    /// The length is the current one when the memory already covers `end`.
    #[inline(always)]
    pub(crate) fn expansion(&self, end: u64, gas_per_word: u64) -> Result<(u64, usize), Halt> {
        let len = self.words.len();
        let before = len.saturating_sub(self.base) as u64;
        // Past `MAX_WORDS` words is out of gas whatever the memory holds, which never passes
        // them; below that bound, `end + 31` cannot overflow, and a shift rounds up where
        // `div_ceil` also tests the remainder.
        if end > 32 * MAX_WORDS {
            return Err(OUT_OF_GAS);
        }
        let after = (end + 31) >> 5;
        if after <= before {
            return Ok((0, len));
        }
        let cost = words_cost(after, gas_per_word) - words_cost(before, gas_per_word);
        // At most `MAX_WORDS` above a base below the buffer's length: far inside `usize`.
        Ok((cost, self.base + after as usize))
    }

    /// Takes the memory to `after` words, as [`Memory::expansion`] gave them: the new words,
    /// which are zero, in place, and true; or false, growing nothing, where the buffer must first
    /// take more. In line and without a call, for a threaded interpreter handler, which keeps
    /// its state in caller-saved registers that a call would make it save.
    #[inline(always)]
    pub(crate) fn take_within(&mut self, after: usize) -> bool {
        if after <= self.words.len() {
            return true;
        }
        if after > self.words.capacity() {
            return false;
        }
        // SAFETY: `after` words are within the capacity.
        unsafe { self.take(after) };
        true
    }

    /// [`Memory::grow`] where the buffer already has room for `end`, through
    /// [`Memory::take_within`]; the tests' way to grow in place by bytes.
    #[cfg(test)]
    pub(crate) fn grow_within(&mut self, end: u64) -> bool {
        let after = self
            .base
            .saturating_add(end.div_ceil(32).min(MAX_WORDS) as usize);
        self.take_within(after)
    }

    /// Room for `after` words: the first allocation that much, then the pool, then past the
    /// pool double what the buffer holds, counted (the module documentation).
    #[cold]
    #[inline(never)]
    fn make_room(&mut self, after: usize) {
        let capacity = self.words.capacity();
        let room = if after > FRAME_POOL_WORDS {
            FRAME_POOL_FALLBACKS.fetch_add(1, Ordering::Relaxed);
            after.max(capacity.saturating_mul(2))
        } else if capacity == 0 {
            after
        } else {
            FRAME_POOL_WORDS
        };
        self.reserve(room);
    }

    /// Room for `total` words. On ZisK the words move to a zeroed allocation, which costs nothing
    /// there (the heap starts zeroed), and all of it counts as zeroed. Elsewhere the buffer grows
    /// in place: the reallocation keeps every byte of the old buffer, the zero words among them,
    /// and the new words are unset.
    fn reserve(&mut self, total: usize) {
        if total <= self.words.capacity() {
            return;
        }
        #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
        {
            let mut words = alloc::vec![[0u64; 4]; total];
            words.clear();
            words.extend_from_slice(&self.words);
            self.words = words;
        }
        #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
        self.words.reserve_exact(total - self.words.len());
    }

    /// Where the zero words past the length end: from the length up to here every word is zero,
    /// and past here, up to the capacity, the words are unset. Never below the length. On ZisK
    /// it is the capacity, since every buffer there is a zeroed allocation ([`Memory::reserve`])
    /// and every word given back is zeroed.
    #[inline(always)]
    fn zeroed(&self) -> usize {
        #[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
        return self.words.capacity();
        #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
        self.zeroed
    }

    /// Takes the words up to `after` in as the memory's, zeroing first those past
    /// [`Memory::zeroed`] (none on ZisK).
    ///
    /// # Safety
    ///
    /// `after` is at least the length and at most the capacity.
    #[inline(always)]
    unsafe fn take(&mut self, after: usize) {
        let zeroed = self.zeroed();
        if after > zeroed {
            // SAFETY: the words from `zeroed`, which is at least the length, to `after` are within
            // the capacity, as the caller guarantees.
            unsafe {
                self.words
                    .as_mut_ptr()
                    .add(zeroed)
                    .write_bytes(0, after - zeroed);
            }
            #[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
            {
                self.zeroed = after;
            }
        }
        // SAFETY: `after` words are within the capacity, and the words past the length up to it
        // are zero now.
        unsafe { self.words.set_len(after) };
    }

    /// Starts a called frame's memory, empty, above this frame's; returns this frame's base,
    /// which [`Memory::pop_frame`] takes back.
    pub(crate) fn push_frame(&mut self) -> usize {
        core::mem::replace(&mut self.base, self.words.len())
    }

    /// Ends the running frame: its words go, and the memory is again that of the frame whose
    /// base is `base`.
    pub(crate) fn pop_frame(&mut self, base: usize) {
        if let Some(frame) = self.words.get_mut(self.base..) {
            zero(frame);
        }
        self.words.truncate(self.base);
        self.base = base;
    }

    /// Where the frame's memory starts in the shared buffer, in bytes: a called frame's
    /// calldata is a range of its caller's memory, named by its place in the buffer.
    pub(crate) fn base_offset(&self) -> usize {
        self.base * 32
    }

    /// The shared buffer's first byte: a caller's range that [`Memory::below`] returns whole
    /// starts `start` bytes past it, and can be read there in place.
    pub(crate) fn buffer(&self) -> *const u8 {
        self.words.as_ptr().cast()
    }

    /// The callers' memories below the frame's, and the frame's own.
    pub(crate) fn split(&mut self) -> (&[u8], &mut [u8]) {
        let base = self.base.min(self.words.len());
        let (below, frame) = self.words.split_at_mut(base);
        // SAFETY: as in `bytes` and `bytes_mut`; the two slices do not overlap.
        unsafe {
            (
                core::slice::from_raw_parts(below.as_ptr().cast::<u8>(), below.len() * 32),
                core::slice::from_raw_parts_mut(frame.as_mut_ptr().cast::<u8>(), frame.len() * 32),
            )
        }
    }

    /// `len` bytes from byte `start` of the callers' memories, empty when they hold fewer.
    pub(crate) fn below(&self, start: usize, len: usize) -> &[u8] {
        let below = self.words.get(..self.base).unwrap_or_default();
        // SAFETY: as in `bytes`.
        let bytes =
            unsafe { core::slice::from_raw_parts(below.as_ptr().cast::<u8>(), below.len() * 32) };
        bytes
            .get(start..start.saturating_add(len))
            .unwrap_or_default()
    }
}

/// Zeroes `words` with one fill: `fill([0; 4])` compiles to a 32-byte fill per word, a DMA call
/// apiece on ZisK.
fn zero(words: &mut [[u64; 4]]) {
    // SAFETY: the slice is writable for its length, and zero bytes are a valid word.
    unsafe { core::ptr::write_bytes(words.as_mut_ptr(), 0, words.len()) };
}

/// `calculate_memory_gas_cost` of `words` 32-byte words: `per_word * words + words^2 / 512`.
fn words_cost(words: u64, gas_per_word: u64) -> u64 {
    gas_per_word * words + words * words / 512
}

/// The byte end of the range `[offset, offset + size)`, 0 for an empty range, which never
/// expands memory (the spec skips a zero size whatever its offset). A non-empty range that
/// ends past 2^64 is out of gas: no gas pays for 2^59 words.
pub fn range_end(offset: &Word, size: &Word) -> Result<u64, Halt> {
    // Limb by limb: an array pattern over the high limbs (`[low, high @ ..]`) copies them by DMA.
    let [size, size_1, size_2, size_3] = *size;
    let size_high = size_1 | size_2 | size_3;
    if size | size_high == 0 {
        return Ok(0);
    }
    let [offset, offset_1, offset_2, offset_3] = *offset;
    if size_high | offset_1 | offset_2 | offset_3 != 0 {
        return Err(OUT_OF_GAS);
    }
    offset.checked_add(size).ok_or(OUT_OF_GAS)
}

/// `memory_write(memory, offset, buffer_read(source, start, size))`: `size` bytes of `source`
/// from `start` on, zero past its end, written at `offset` of a memory already expanded over
/// them. A start past 64 bits reads only zeros, as Python's slice of a shorter buffer does.
pub fn write_padded(
    memory: &mut [u8],
    offset: usize,
    size: usize,
    source: &[u8],
    start: &Word,
) -> Result<(), Halt> {
    let destination = memory
        .get_mut(offset..offset.saturating_add(size))
        .ok_or(OUT_OF_GAS)?;
    let start = match start {
        [low, 0, 0, 0] => usize::try_from(*low).unwrap_or(usize::MAX),
        _ => usize::MAX,
    };
    let available = source.get(start..).unwrap_or_default();
    let copied = available.len().min(size);
    let (head, tail) = destination.split_at_mut(copied);
    head.copy_from_slice(available.get(..copied).unwrap_or_default());
    tail.fill(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(value: u64) -> Word {
        [value, 0, 0, 0]
    }

    #[test]
    fn expansion_costs_follow_the_spec_formula() {
        let mut memory = Memory::default();
        memory.reset(1_000_000);
        assert_eq!(memory.expansion_cost(0, 3), Ok(0));
        // One word: 3 * 1 + 1 / 512 = 3.
        assert_eq!(memory.expansion_cost(1, 3), Ok(3));
        assert_eq!(memory.expansion_cost(32, 3), Ok(3));
        assert_eq!(memory.expansion_cost(33, 3), Ok(6));
        // 1,024 words: 3,072 + 2,048.
        assert_eq!(memory.expansion_cost(32 * 1024, 3), Ok(5120));
        memory.grow(33);
        assert_eq!(memory.len(), 64);
        // Cumulative: growing from 2 words to 1,024 costs the difference.
        assert_eq!(memory.expansion_cost(32 * 1024, 3), Ok(5120 - 6));
        assert_eq!(memory.expansion_cost(64, 3), Ok(0));
        assert_eq!(
            memory.expansion_cost(32 * MAX_WORDS + 1, 3),
            Err(OUT_OF_GAS)
        );
    }

    /// `expansion` prices every end as `expansion_cost` does and names the length that covers
    /// it, in a frame and in its caller, as the memory grows in place and past the buffer.
    #[test]
    fn expansion_prices_every_end_as_expansion_cost_through_frames_and_growth() {
        fn check(memory: &Memory) {
            for end in (0..40 * 32).chain([
                32 * 700,
                32 * 700 + 1,
                32 * MAX_WORDS - 1,
                32 * MAX_WORDS,
                32 * MAX_WORDS + 1,
                u64::MAX,
            ]) {
                let expansion = memory.expansion(end, 3);
                assert_eq!(
                    expansion.map(|(cost, _)| cost),
                    memory.expansion_cost(end, 3),
                    "end {end}"
                );
                if let Ok((_, after)) = expansion {
                    let covered = end.div_ceil(32) as usize;
                    assert_eq!(
                        after,
                        memory.words.len().max(memory.base + covered),
                        "end {end}"
                    );
                }
            }
        }
        let mut memory = Memory::default();
        memory.reset(10_000_000);
        check(&memory);
        for end in [32, 33, 1_000, 32 * 600] {
            let (_, after) = memory.expansion(end, 3).unwrap();
            assert!(memory.take_within(after));
            check(&memory);
        }
        let caller = memory.push_frame();
        check(&memory);
        let (_, after) = memory.expansion(32 * 800, 3).unwrap();
        assert!(memory.take_within(after));
        check(&memory);
        memory.pop_frame(caller);
        check(&memory);
        assert_eq!(memory.len(), 32 * 600);
        // Past the buffer's room `take_within` takes nothing; `grow` takes it.
        let room = memory.words.capacity() as u64;
        let (_, after) = memory.expansion(32 * (room + 1), 3).unwrap();
        assert!(!memory.take_within(after));
        assert_eq!(memory.len(), 32 * 600);
        memory.grow(32 * (room + 1));
        check(&memory);
    }

    #[test]
    fn growth_zero_fills_only_the_new_words_and_never_reallocates() {
        let mut memory = Memory::default();
        memory.reset(100_000);
        let capacity = memory.words.capacity();
        let start = memory.words.as_ptr();
        memory.grow(40);
        memory.bytes_mut()[0..40].fill(0xaa);
        memory.grow(96);
        assert_eq!(memory.len(), 96);
        assert!(memory.bytes()[..40].iter().all(|byte| *byte == 0xaa));
        assert!(memory.bytes()[64..].iter().all(|byte| *byte == 0));
        // Everything 100,000 gas can buy fits in the reservation.
        let mut end = 32;
        while memory.expansion_cost(end, 3).unwrap() <= 100_000 {
            end += 32;
        }
        memory.grow(end - 32);
        assert_eq!(memory.words.capacity(), capacity);
        assert_eq!(memory.words.as_ptr(), start);
        assert_eq!(memory.bytes().as_ptr() as usize % 8, 0);
        memory.reset(0);
        assert!(memory.is_empty());
    }

    /// Growth in place matches `grow` where the buffer has room, zero-filling only the new
    /// words, and changes nothing where it has not.
    #[test]
    fn growth_in_place_matches_grow_and_stops_at_the_buffer_room() {
        let mut memory = Memory::default();
        // No room yet: nothing grows.
        assert!(!memory.grow_within(32));
        assert!(memory.is_empty());
        memory.reset(10_000);
        let capacity = memory.words.capacity();
        assert!(memory.grow_within(40));
        assert_eq!(memory.len(), 64);
        memory.bytes_mut().fill(0x5a);
        // Within the current size: nothing to do.
        assert!(memory.grow_within(64));
        assert_eq!(memory.len(), 64);
        assert!(memory.grow_within(97));
        assert_eq!(memory.len(), 128);
        assert!(memory.bytes()[..64].iter().all(|byte| *byte == 0x5a));
        assert!(memory.bytes()[64..].iter().all(|byte| *byte == 0));
        // A called frame grows from its own base.
        let caller = memory.push_frame();
        assert!(memory.grow_within(1));
        assert_eq!(memory.len(), 32);
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.pop_frame(caller);
        assert_eq!(memory.len(), 128);
        // Past the room: false, and the memory is as it was.
        assert!(!memory.grow_within(32 * capacity as u64 + 1));
        assert_eq!(memory.len(), 128);
        assert_eq!(memory.words.capacity(), capacity);
    }

    /// Words a frame gave back, or a transaction left, read zero when a later growth takes them
    /// again, through `grow_within`, `grow` and a reallocation in between.
    #[test]
    fn words_given_back_read_zero_when_taken_again() {
        let mut memory = Memory::default();
        memory.reset(10_000);
        assert!(memory.grow_within(64));
        memory.bytes_mut().fill(0x7e);
        let caller = memory.push_frame();
        assert!(memory.grow_within(96));
        memory.bytes_mut().fill(0x3c);
        memory.pop_frame(caller);
        assert!(memory.bytes().iter().all(|byte| *byte == 0x7e));
        // A new frame takes the given-back words with no fill: they are zero.
        let caller = memory.push_frame();
        assert!(memory.grow_within(64));
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.bytes_mut().fill(0x55);
        memory.pop_frame(caller);
        // Past every word zeroed so far, and through `grow`.
        let caller = memory.push_frame();
        memory.grow(32 * 8);
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.bytes_mut().fill(0x66);
        memory.pop_frame(caller);
        // A reallocation keeps the zero words; then the next transaction's memory.
        let capacity = memory.words.capacity();
        let caller = memory.push_frame();
        memory.grow(32 * (capacity as u64 + 1));
        assert!(memory.words.capacity() > capacity);
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.bytes_mut().fill(0x11);
        memory.pop_frame(caller);
        memory.reset(0);
        memory.grow(32 * (capacity as u64 + 1));
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
    }

    /// A growth past every word zeroed so far fills them: words the buffer holds but never
    /// zeroed (here dirtied in place) read zero once taken, through `grow_within` and `grow`.
    /// The host's path: on ZisK every buffer is a zeroed allocation.
    #[test]
    fn growth_past_the_zeroed_words_fills_them() {
        let mut memory = Memory::default();
        memory.reset(10_000);
        for word in memory.words.spare_capacity_mut() {
            word.write([u64::MAX; 4]);
        }
        assert!(memory.grow_within(64));
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.grow(32 * 5);
        assert_eq!(memory.len(), 32 * 5);
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn padded_writes_read_zeros_past_the_source() {
        let source = [1u8, 2, 3, 4];
        let mut memory = [0xaau8; 8];
        write_padded(&mut memory, 1, 6, &source, &word(2)).unwrap();
        assert_eq!(memory, [0xaa, 3, 4, 0, 0, 0, 0, 0xaa]);
        // A start past the source, or past 64 bits, writes zeros over what was there.
        let mut memory = [0xaau8; 4];
        write_padded(&mut memory, 0, 4, &source, &word(9)).unwrap();
        assert_eq!(memory, [0; 4]);
        let mut memory = [0xaau8; 4];
        write_padded(&mut memory, 0, 2, &source, &[0, 1, 0, 0]).unwrap();
        assert_eq!(memory, [0, 0, 0xaa, 0xaa]);
        write_padded(&mut memory, 0, 0, &source, &word(0)).unwrap();
        assert_eq!(
            write_padded(&mut memory, 3, 2, &source, &word(0)),
            Err(OUT_OF_GAS)
        );
    }

    /// Any high limb of a non-empty range's offset or size is out of gas, each on its own.
    #[test]
    fn every_high_limb_of_a_range_is_out_of_gas() {
        for limb in 1..4 {
            let mut high = [0; 4];
            high[limb] = 1;
            assert_eq!(
                range_end(&high, &word(1)),
                Err(OUT_OF_GAS),
                "offset limb {limb}"
            );
            assert_eq!(
                range_end(&word(1), &high),
                Err(OUT_OF_GAS),
                "size limb {limb}"
            );
            // An empty range ignores the offset's high limbs.
            assert_eq!(
                range_end(&high, &word(0)),
                Ok(0),
                "empty, offset limb {limb}"
            );
        }
    }

    #[test]
    fn ranges_saturate_instead_of_wrapping() {
        assert_eq!(range_end(&word(5), &word(0)), Ok(0));
        // A zero size ignores the offset, however large.
        assert_eq!(range_end(&[0, 0, 0, 1], &word(0)), Ok(0));
        assert_eq!(range_end(&word(5), &word(32)), Ok(37));
        assert_eq!(range_end(&word(u64::MAX), &word(1)), Err(OUT_OF_GAS));
        assert_eq!(range_end(&[0, 1, 0, 0], &word(1)), Err(OUT_OF_GAS));
        assert_eq!(range_end(&word(0), &[0, 0, 1, 0]), Err(OUT_OF_GAS));
    }

    #[test]
    fn a_called_frame_memory_sits_above_its_callers_and_leaves_it_intact() {
        let mut memory = Memory::default();
        memory.grow(64);
        memory.bytes_mut()[..64].fill(0x11);
        let caller = memory.push_frame();
        assert_eq!(caller, 0);
        assert!(memory.is_empty());
        assert_eq!(memory.base_offset(), 64);
        // The caller's bytes are below; the new frame's memory starts empty and zeroed.
        assert_eq!(memory.below(32, 8), &[0x11; 8]);
        assert_eq!(memory.below(60, 10), b"");
        assert_eq!(memory.expansion_cost(32, 3), Ok(3));
        memory.grow(40);
        assert_eq!(memory.len(), 64);
        assert!(memory.bytes().iter().all(|byte| *byte == 0));
        memory.bytes_mut().fill(0x22);
        let (below, frame) = memory.split();
        assert_eq!((below.len(), frame.len()), (64, 64));
        frame[..4].copy_from_slice(&below[..4]);
        assert_eq!(&memory.bytes()[..5], &[0x11, 0x11, 0x11, 0x11, 0x22]);
        memory.pop_frame(caller);
        assert_eq!(memory.len(), 64);
        assert!(memory.bytes().iter().all(|byte| *byte == 0x11));
        // The next called frame's words are zeroed again, though the buffer held 0x22 there.
        memory.push_frame();
        memory.grow(1);
        assert_eq!(memory.bytes(), &[0; 32]);
    }

    /// The cheapest call that takes a frame one level deeper: ADDRESS, a self-STATICCALL and
    /// the pushes of its arguments.
    const CHEAPEST_CALL: u64 = 112;

    /// The most frames a transaction runs: depth 0 to the call depth limit, 1,024.
    const MAX_FRAMES: u32 = 1_025;

    /// `max_w (w - t (3w + w^2 / 512 - 1))` over every `w` of at least 0: the most words a
    /// frame whose gas weighs `t` a unit can hold beyond what it pays.
    fn frame_value(t: f64) -> f64 {
        if 3.0 * t >= 1.0 {
            return t;
        }
        128.0 * (1.0 - 3.0 * t).powi(2) / t + t
    }

    /// An upper bound on the live words of any chain of frames from `gas` at its top, for one
    /// `lambda`. Frame `d` expands to `w_d` words, paying `cost(w_d)`, at least
    /// `3 w_d + w_d^2 / 512 - 1` once rounded down, calls with at least [`CHEAPEST_CALL`] gas,
    /// and its child gets `g_{d+1} <= R - floor(R / 64) <= 63 (R + 1) / 64` of what is left.
    /// Weighing frame `d`'s gas by `a_d = (64/63)^(d-1)` then gives
    /// `sum a_d cost(w_d) + (CHEAPEST_CALL - 1) sum_{d<D} a_d <= gas`, so for every `lambda`
    /// the words are at most `lambda gas + sum_d frame_value(lambda a_d) -
    /// lambda (CHEAPEST_CALL - 1) sum_{d<D} a_d`, whatever each level's split; the deepest
    /// chain's is the bound.
    fn bound_at(lambda: f64, gas: u64) -> f64 {
        let mut words = lambda * gas as f64;
        let mut best = f64::MIN;
        let mut weight = 1.0;
        for frame in 0..MAX_FRAMES {
            if frame > 0 {
                // The frame above it pays the call.
                words -= lambda * (CHEAPEST_CALL - 1) as f64 * weight;
                weight *= 64.0 / 63.0;
            }
            words += frame_value(lambda * weight);
            best = best.max(words);
        }
        best
    }

    /// The least [`bound_at`] over `lambda`, found by a golden-section search: any `lambda`
    /// bounds every chain, so the search only decides how tight the bound is.
    fn live_words_bound(gas: u64) -> f64 {
        let at = |x: f64| bound_at(x.exp(), gas);
        let (mut low, mut high) = ((1e-7f64).ln(), (0.5f64).ln());
        for _ in 0..200 {
            let third = (high - low) / 3.0;
            if at(low + third) < at(high - third) {
                high -= third;
            } else {
                low += third;
            }
        }
        at((low + high) / 2.0)
    }

    fn cost(words: u64) -> u64 {
        3 * words + words * words / 512
    }

    /// The most words `gas` expands a memory to.
    fn affordable(gas: u64) -> u64 {
        let mut words = (512 * u128::from(gas)).isqrt() as u64;
        while words > 0 && cost(words) > gas {
            words -= 1;
        }
        words
    }

    /// The live words of a chain from `gas` that gives frame `d` the words where its marginal
    /// word costs `1 / lambda` of the top's gas, under the integer rules: a real transaction's
    /// chain, short of what its frames pay for their instructions.
    fn chain_words(lambda: f64, gas: u64) -> u64 {
        let (mut gas, mut words, mut weight) = (gas, 0, 1.0);
        for _ in 1..MAX_FRAMES {
            let t = lambda * weight;
            if 3.0 * t >= 1.0 {
                break;
            }
            let frame = ((256.0 * (1.0 - 3.0 * t) / t) as u64)
                .min(affordable(gas.saturating_sub(CHEAPEST_CALL)));
            if frame == 0 {
                break;
            }
            let left = gas - cost(frame) - CHEAPEST_CALL;
            gas = left - left / 64;
            words += frame;
            weight *= 64.0 / 63.0;
        }
        words + affordable(gas)
    }

    #[test]
    fn frame_pool_is_the_most_live_memory_a_transaction_under_the_cap_holds() {
        use crate::fork::{Amsterdam, Bpo2, Fork, Osaka};
        for tx_base in [Amsterdam::TX_BASE, Bpo2::TX_BASE, Osaka::TX_BASE] {
            let gas = Amsterdam::TX_MAX_GAS_LIMIT - tx_base;
            let bound = live_words_bound(gas);
            // Whole words, past the float's rounding.
            let most = (bound + 1e-3).floor() as usize;
            assert!(most <= FRAME_POOL_WORDS, "{bound} words from {gas} gas");
        }
        // And a chain from the smallest intrinsic gas comes within 64 words of the pool.
        let gas = Amsterdam::TX_MAX_GAS_LIMIT - Amsterdam::TX_BASE;
        let mut reached = 0;
        let mut lambda = 0.015;
        while lambda < 0.03 {
            reached = reached.max(chain_words(lambda, gas));
            lambda *= 1.000_02;
        }
        assert!((reached as f64) <= live_words_bound(gas), "{reached}");
        assert!(
            reached as usize + 64 >= FRAME_POOL_WORDS,
            "{reached} words reached"
        );
    }

    #[test]
    fn frame_pool_is_taken_once_and_past_it_the_buffer_doubles_counted() {
        let mut memory = Memory::default();
        memory.reset(0);
        memory.grow(32 * 100);
        assert_eq!(memory.words.capacity(), 100, "the first expansion as asked");
        memory.bytes_mut().fill(0x11);
        let caller = memory.push_frame();
        memory.grow(32);
        assert_eq!(memory.words.capacity(), FRAME_POOL_WORDS);
        let pool = memory.words.as_ptr();
        let fallbacks = frame_pool_fallbacks();
        // Every word of the pool, then one more.
        let room = (FRAME_POOL_WORDS - 100) as u64;
        memory.grow(32 * room);
        assert_eq!(memory.words.as_ptr(), pool, "within the pool nothing moves");
        memory.bytes_mut().fill(0x22);
        memory.grow(32 * (room + 1));
        assert!(frame_pool_fallbacks() > fallbacks);
        assert!(memory.words.capacity() >= 2 * FRAME_POOL_WORDS);
        assert_eq!(memory.len() as u64, 32 * (room + 1));
        assert!(
            memory.bytes()[..32 * room as usize]
                .iter()
                .all(|byte| *byte == 0x22)
        );
        assert!(
            memory.bytes()[32 * room as usize..]
                .iter()
                .all(|byte| *byte == 0)
        );
        memory.pop_frame(caller);
        assert!(memory.bytes().iter().all(|byte| *byte == 0x11));
        // The next transaction finds the grown buffer and needs no more.
        let capacity = memory.words.capacity();
        memory.reset(0);
        memory.grow(32 * FRAME_POOL_WORDS as u64);
        assert_eq!(memory.words.capacity(), capacity);
    }
}
