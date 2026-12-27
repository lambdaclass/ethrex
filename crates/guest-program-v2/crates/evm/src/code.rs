//! Code prepared for execution: one copy into an 8-aligned, zero-padded buffer (a DMA `memcpy`
//! on ZisK), and its JUMPDEST bitmap (`vm/runtime.py:get_valid_jump_destinations`), built by
//! ZisK's `jump_dest` syscall with a software walk as the host arm and as the fallback.
//!
//! The padding is what lets the interpreter read the code without bounds checks: PUSH1..PUSH32
//! immediates past the end read zeros, as `buffer_read` pads them, and the byte at any `pc` from
//! `len` to `len + 32` (where a PUSH32 at the last byte leaves it) is 0x00, STOP, which ends the
//! frame exactly as `pc >= len(code)` does. A PUSH wider than 4 bytes reads whole words that end
//! at its last immediate byte, so they start up to 6 bytes before its opcode.
//!
//! A [`Code`] owns its buffers. The frames of a transaction run codes prepared into a
//! [`CodeArena`] instead: fixed-size chunks that are never reallocated, filled back to back and
//! emptied back to a [`ArenaMark`], so a code prepared in a frame that fails gives its words to
//! the next one. ZisK's allocator never frees, so a buffer per call or per deployment would add
//! up over a block; the arena holds at most the codes that are live, plus the tail a chunk
//! leaves when the next code does not fit in it. [`CodeCache`] finds a code by its hash in an
//! arena, so a code is copied and analyzed once while the frames that prepared it stand.
//!
//! A cache kept for a whole block would hold every distinct code the block runs, and a cold
//! call costs about 3,000 gas whatever the size of the code it reaches: a valid 60,000,000-gas
//! block can call 19,800 distinct 24 KiB codes, 550 MB prepared, and one 2^24-gas transaction
//! 5,500 distinct 64 KiB ones, 400 MB. So the block's cache takes codes only within
//! [`CODE_CACHE_BUDGET`] of chunks; a code it has no room for is prepared for its frame alone
//! and dropped when the frame ends.

use alloc::boxed::Box;
use alloc::vec::Vec;

use primitives::chunks::Chunks;
use primitives::{B256, HashTable};

/// Zero bytes before the code; one word keeps the code itself 8-aligned for the syscall.
const FRONT: usize = 8;
/// Zero bytes after the code: 32 immediate bytes of a PUSH32 at the last code byte, the STOP
/// after them, and the byte after that STOP, which the interpreter's pair dispatch reads with it.
const BACK: usize = 34;

/// The words of a code of `len` bytes with its padding.
fn padded_words(len: usize) -> usize {
    (FRONT + len + BACK).div_ceil(8)
}

/// Copies `code` into `padded` (zeroed, [`padded_words`] long) and sets its JUMPDEST bits in
/// `jump_dests` (zeroed, `len.div_ceil(64)` long).
fn prepare(code: &[u8], padded: &mut [u64], jump_dests: &mut [u64]) {
    let len = code.len();
    if let Some(target) = as_bytes_mut(padded).get_mut(FRONT..FRONT + len) {
        target.copy_from_slice(code);
    }
    if !analyze_with_syscall(padded, len, jump_dests) {
        analyze(code, jump_dests);
    }
}

pub struct Code {
    /// The bitmap, then the padded code, as [`CodeView`] reads them.
    prepared: Vec<u64>,
    len: usize,
}

impl Code {
    pub fn new(code: &[u8]) -> Self {
        let len = code.len();
        let mut prepared = alloc::vec![0u64; prepared_words(len)];
        let (jump_dests, padded) = prepared.split_at_mut(len.div_ceil(64));
        prepare(code, padded, jump_dests);
        Self { prepared, len }
    }

    pub fn view(&self) -> CodeView<'_> {
        CodeView {
            prepared: &self.prepared,
            len: self.len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_jump_dest(&self, dest: u64) -> bool {
        self.view().is_jump_dest(dest)
    }

    /// The code itself, without the padding.
    pub fn bytes(&self) -> &[u8] {
        self.view().bytes()
    }

    /// The byte at `pc`: the code, then zeros (STOP) through `len + BACK`.
    pub fn byte(&self, pc: usize) -> u8 {
        self.view().byte(pc)
    }

    /// Code byte 0; the bytes from `FRONT` before it to `BACK` past the end are readable.
    #[cfg(test)]
    pub(crate) fn start(&self) -> *const u8 {
        self.view().start()
    }
}

/// A prepared code where it lies: in a [`Code`] or in a [`CodeArena`].
#[derive(Clone, Copy)]
pub struct CodeView<'a> {
    /// The bitmap, `len.div_ceil(64)` words in which bit `i % 64` of word `i / 64` is set when
    /// byte `i` is a valid jump destination; then `FRONT` zero bytes, the code and at least
    /// `BACK` zero bytes, in whole words. The bitmap ends at the zero `FRONT` word, so the
    /// interpreter bounds a bitmap read by the code's start.
    prepared: &'a [u64],
    len: usize,
}

impl<'a> CodeView<'a> {
    /// The empty code, which stops at once.
    pub const EMPTY: CodeView<'static> = CodeView {
        prepared: &[0; 6],
        len: 0,
    };

    fn jump_dests(&self) -> &'a [u64] {
        self.prepared
            .get(..self.len.div_ceil(64))
            .unwrap_or_default()
    }

    /// `FRONT` zero bytes, the code, then at least `BACK` zero bytes.
    fn words(&self) -> &'a [u64] {
        self.prepared
            .get(self.len.div_ceil(64)..)
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_jump_dest(&self, dest: u64) -> bool {
        dest < self.len as u64
            && self
                .jump_dests()
                .get((dest / 64) as usize)
                .is_some_and(|word| (word >> (dest % 64)) & 1 == 1)
    }

    /// The code itself, without the padding.
    pub fn bytes(&self) -> &'a [u8] {
        as_bytes(self.words())
            .get(FRONT..FRONT + self.len)
            .unwrap_or_default()
    }

    /// The byte at `pc`: the code, then zeros (STOP) through `len + BACK`.
    pub fn byte(&self, pc: usize) -> u8 {
        as_bytes(self.words())
            .get(FRONT.saturating_add(pc))
            .copied()
            .unwrap_or(0)
    }

    /// Code byte 0; the bytes from `FRONT` before it to `BACK` past the end are readable.
    pub(crate) fn start(&self) -> *const u8 {
        as_bytes(self.words()).as_ptr().wrapping_add(FRONT)
    }

    /// The bitmap's first word, from which the words up to [`CodeView::start`] are readable.
    pub(crate) fn jump_dest_words(&self) -> *const u64 {
        self.prepared.as_ptr()
    }
}

/// A [`CodeView`] without its borrow: what a frame of the frame stack keeps, which lives for
/// the block and runs codes of the block's caches (`crate::frames`).
#[derive(Clone, Copy)]
pub(crate) struct RawCode {
    prepared: *const u64,
    words: usize,
    len: usize,
}

impl RawCode {
    pub(crate) fn of(view: CodeView<'_>) -> Self {
        Self {
            prepared: view.prepared.as_ptr(),
            words: view.prepared.len(),
            len: view.len,
        }
    }

    /// The view this was made from.
    ///
    /// # Safety
    ///
    /// The words the view was made from are still allocated and unchanged.
    pub(crate) unsafe fn view<'a>(self) -> CodeView<'a> {
        CodeView {
            // SAFETY: the caller's; the view held these words when it was made.
            prepared: unsafe { core::slice::from_raw_parts(self.prepared, self.words) },
            len: self.len,
        }
    }
}

/// Words in a chunk: 512 KiB, several of the largest codes a transaction deploys or creates
/// with (a 131,072-byte initcode takes 18,438 words with its bitmap).
const CHUNK_WORDS: usize = 1 << 16;

/// The chunk memory a block's code cache may hold: 32 MiB, above the prepared code of even
/// code-heavy blocks (a few hundred distinct codes), so ordinary blocks never meet it, while a
/// crafted block that calls more distinct code than
/// that prepares the rest per frame and keeps the heap bounded.
pub const CODE_CACHE_BUDGET: usize = 32 << 20;

/// The words a prepared code of `len` bytes takes: its bitmap and its padded copy.
fn prepared_words(len: usize) -> usize {
    len.div_ceil(64) + padded_words(len)
}

/// Prepared codes back to back in chunks that are never reallocated (the module documentation).
#[derive(Default)]
pub struct CodeArena {
    chunks: Vec<Vec<u64>>,
    /// The chunk being filled; the ones after it are empty, whatever they still hold.
    current: usize,
}

/// Where a [`CodeArena`] was filled to; truncating to it drops every code prepared since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaMark {
    chunk: usize,
    used: usize,
}

/// A code in a [`CodeArena`], valid until the arena is truncated below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeRef {
    chunk: usize,
    start: usize,
    len: usize,
}

impl CodeArena {
    pub fn mark(&self) -> ArenaMark {
        ArenaMark {
            chunk: self.current,
            used: self.chunks.get(self.current).map_or(0, Vec::len),
        }
    }

    /// Drops every code prepared since `mark`, keeping their words for the next ones.
    pub fn truncate(&mut self, mark: ArenaMark) {
        if let Some(chunk) = self.chunks.get_mut(mark.chunk) {
            chunk.truncate(mark.used);
        }
        self.current = mark.chunk;
    }

    /// The words of the chunks up to the one being filled: what the codes here hold, their
    /// tails included.
    pub fn reserved_words(&self) -> usize {
        self.chunks
            .iter()
            .take(self.current.saturating_add(1))
            .map(Vec::capacity)
            .sum()
    }

    /// The words of every chunk the arena allocated, those kept past a truncation included.
    #[cfg(test)]
    pub(crate) fn allocated_words(&self) -> usize {
        self.chunks.iter().map(Vec::capacity).sum()
    }

    /// The chunk words a code of `words` words would add to [`CodeArena::reserved_words`]: none
    /// when it fits in the chunk being filled, else the next chunk's.
    fn added_words(&self, words: usize) -> usize {
        let fits = |chunk: &Vec<u64>| chunk.capacity() - chunk.len() >= words;
        if self.chunks.get(self.current).is_some_and(fits) {
            return 0;
        }
        let next = if self.chunks.is_empty() {
            0
        } else {
            self.current + 1
        };
        match self.chunks.get(next) {
            Some(chunk) if chunk.capacity() >= words => chunk.capacity(),
            _ => words.max(CHUNK_WORDS),
        }
    }

    /// Copies `code` in after the codes already here and analyzes it. A code that does not fit
    /// in the current chunk's room starts the next chunk, which is allocated only when no
    /// earlier truncation left one large enough.
    pub fn prepare(&mut self, code: &[u8]) -> CodeRef {
        let len = code.len();
        let words = prepared_words(len);
        let fits = |chunk: &Vec<u64>| chunk.capacity() - chunk.len() >= words;
        if !self.chunks.get(self.current).is_some_and(fits) {
            let next = if self.chunks.is_empty() {
                0
            } else {
                self.current + 1
            };
            match self.chunks.get_mut(next) {
                Some(chunk) if chunk.capacity() >= words => chunk.clear(),
                // Only a code larger than a chunk, which only a pre-state can hold, replaces one.
                Some(chunk) => *chunk = Vec::with_capacity(words.max(CHUNK_WORDS)),
                None => self.chunks.push(Vec::with_capacity(words.max(CHUNK_WORDS))),
            }
            self.current = next;
        }
        let Some(chunk) = self.chunks.get_mut(self.current) else {
            return CodeRef {
                chunk: usize::MAX,
                start: 0,
                len: 0,
            };
        };
        let start = chunk.len();
        chunk.resize(start + words, 0);
        if let Some(prepared) = chunk.get_mut(start..) {
            let (jump_dests, padded) = prepared.split_at_mut(len.div_ceil(64));
            prepare(code, padded, jump_dests);
        }
        CodeRef {
            chunk: self.current,
            start,
            len,
        }
    }

    /// The code `code` refers to; the empty code for a reference the arena was truncated below.
    pub fn view(&self, code: CodeRef) -> CodeView<'_> {
        let words = prepared_words(code.len);
        let prepared = self
            .chunks
            .get(code.chunk)
            .filter(|_| code.chunk <= self.current)
            .and_then(|chunk| chunk.get(code.start..code.start.checked_add(words)?));
        match prepared {
            Some(prepared) => CodeView {
                prepared,
                len: code.len,
            },
            None => CodeView::EMPTY,
        }
    }
}

/// Prepared codes by hash in an arena (the module documentation). An entry is found through
/// the list of the codes in the order they were prepared, which truncation shortens, so an
/// index whose list entry is gone, or holds another hash, is stale and the code is prepared
/// again.
pub struct CodeCache {
    arena: CodeArena,
    index: HashTable<B256, u32>,
    prepared: Chunks<(B256, CodeRef)>,
    /// The codes found or prepared last, by their hash's first byte, in front of the index.
    recent: Box<[Recent; RECENT]>,
    /// Advanced when codes of the index leave the cache: a [`Recent`] of an earlier epoch may
    /// name a code that is gone.
    epoch: u64,
    /// How many times the codes changed: a frame runs a raw view of its code, which no change
    /// may come between the view's making and the run's end (`crate::frames`).
    #[cfg(any(test, debug_assertions))]
    generation: u64,
}

impl Default for CodeCache {
    fn default() -> Self {
        Self {
            arena: CodeArena::default(),
            index: HashTable::with_capacity(0),
            prepared: Chunks::new(),
            recent: Box::new([Recent::NONE; RECENT]),
            epoch: 1,
            #[cfg(any(test, debug_assertions))]
            generation: 0,
        }
    }
}

/// The places of [`CodeCache::recent`]. A block's frames start about 300 distinct codes, and
/// most finds are of a code found or prepared shortly before, so most of the finds the index
/// would answer are answered here: a compare of the hash, where the index takes a fold, a probe,
/// the entry's compare and the list's.
const RECENT: usize = 128;

/// A code [`CodeCache::find`] found or [`CodeCache::insert`] prepared, kept at the place its
/// hash's first byte picks.
#[derive(Clone, Copy)]
struct Recent {
    hash: B256,
    code: CodeRef,
    /// The cache's epoch when it was kept here; it holds only in that epoch.
    epoch: u64,
}

impl Recent {
    /// A place nothing was kept at: epoch 0, which the cache's never is.
    const NONE: Self = Self {
        hash: B256::ZERO,
        code: CodeRef {
            chunk: 0,
            start: 0,
            len: 0,
        },
        epoch: 0,
    };
}

/// Where a [`CodeCache`] was filled to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheMark {
    arena: ArenaMark,
    prepared: usize,
}

impl CodeCache {
    /// The code prepared under `hash`, if it is here: the one kept at its place in
    /// [`CodeCache::recent`] when it is the same hash in the current epoch, or the index's, then
    /// kept there.
    pub(crate) fn find(&mut self, hash: &B256) -> Option<CodeRef> {
        let recent = &mut self.recent[usize::from(hash.0[0]) % RECENT];
        if recent.epoch == self.epoch && recent.hash == *hash {
            return Some(recent.code);
        }
        let code = self
            .index
            .get(hash)
            .and_then(|at| self.prepared.get(*at))
            .filter(|(prepared, _)| prepared == hash)
            .map(|(_, code)| *code)?;
        *recent = Recent {
            hash: *hash,
            code,
            epoch: self.epoch,
        };
        Some(code)
    }

    /// The code whose hash is `hash`, prepared from `code` unless it is here already. The
    /// caller has found `code` under `hash` in the state.
    pub fn get_or_prepare(&mut self, hash: &B256, code: &[u8]) -> CodeRef {
        crypto::profile_scope!(CodePreparation);
        if let Some(code) = self.find(hash) {
            return code;
        }
        self.insert(hash, code)
    }

    /// [`CodeCache::get_or_prepare`], unless preparing the code would take the cache's chunks
    /// past `budget` bytes.
    pub fn get_or_prepare_within(
        &mut self,
        hash: &B256,
        code: &[u8],
        budget: usize,
    ) -> Option<CodeRef> {
        crypto::profile_scope!(CodePreparation);
        if let Some(code) = self.find(hash) {
            return Some(code);
        }
        let words =
            self.arena.reserved_words() + self.arena.added_words(prepared_words(code.len()));
        if words.saturating_mul(8) > budget {
            return None;
        }
        Some(self.insert(hash, code))
    }

    /// Prepares `code` without an entry to find it by: an initcode, which runs once.
    pub fn prepare_unindexed(&mut self, code: &[u8]) -> CodeRef {
        crypto::profile_scope!(CodePreparation);
        self.changed();
        self.arena.prepare(code)
    }

    fn insert(&mut self, hash: &B256, code: &[u8]) -> CodeRef {
        self.changed();
        let prepared = self.arena.prepare(code);
        // Past u32::MAX codes the entry is not kept and the code is prepared at each use.
        if let Some(at) = self.prepared.push((*hash, prepared)) {
            self.index.insert(*hash, at);
            // Only a code of the index: a truncation that drops one advances the epoch.
            self.recent[usize::from(hash.0[0]) % RECENT] = Recent {
                hash: *hash,
                code: prepared,
                epoch: self.epoch,
            };
        }
        prepared
    }

    pub fn view(&self, code: CodeRef) -> CodeView<'_> {
        self.arena.view(code)
    }

    pub fn mark(&self) -> CacheMark {
        CacheMark {
            arena: self.arena.mark(),
            prepared: self.prepared.len(),
        }
    }

    /// Drops the codes prepared since `mark`.
    pub fn truncate(&mut self, mark: CacheMark) {
        self.changed();
        // Codes of the index go, and the places of later ones may hold other codes: what
        // `recent` kept no longer holds. A code prepared before `mark`, which stays, is found
        // in the index again.
        if self.prepared.len() > mark.prepared {
            self.epoch += 1;
        }
        while self.prepared.len() > mark.prepared {
            self.prepared.pop();
        }
        self.arena.truncate(mark.arena);
    }

    /// Drops every code, keeping the chunks for the next ones. A [`CodeRef`] into the cache
    /// reads as the empty code or another code afterwards, so only a caller that holds none
    /// may empty it.
    pub fn clear(&mut self) {
        self.truncate(CacheMark {
            arena: ArenaMark { chunk: 0, used: 0 },
            prepared: 0,
        });
    }

    #[inline(always)]
    fn changed(&mut self) {
        #[cfg(any(test, debug_assertions))]
        {
            self.generation += 1;
        }
    }

    /// How many times the codes changed.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The chunk memory the cache's codes hold, in bytes.
    pub fn bytes(&self) -> usize {
        self.arena.reserved_words().saturating_mul(8)
    }

    /// The chunk memory the cache allocated, in bytes, the chunks it keeps for reuse included.
    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.arena.allocated_words().saturating_mul(8)
    }
}

fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: a u64 slice is readable as bytes over the same span; u8 has no alignment or
    // validity requirement.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
}

fn as_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as in `as_bytes`, and every byte pattern is a valid u64.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) }
}

/// The spec's walk: 0x5B is a destination, PUSH1..PUSH32 skip their immediates, and every other
/// byte (DUPN, SWAPN and EXCHANGE included, and bytes that are no opcode) is one byte.
fn analyze(code: &[u8], jump_dests: &mut [u64]) {
    let mut pc = 0;
    while let Some(&op) = code.get(pc) {
        if op == 0x5b {
            if let Some(word) = jump_dests.get_mut(pc / 64) {
                *word |= 1 << (pc % 64);
            }
        } else if (0x60..=0x7f).contains(&op) {
            pc += usize::from(op - 0x5f);
        }
        pc += 1;
    }
}

/// The bitmap from ZisK's `jump_dest` syscall, which walks the code as [`analyze`] does. False
/// when it was not called: on the host, for empty code, or when `bin/zisk`'s wrapper refused
/// a misaligned buffer (a release ziskemu only debug-asserts alignment, and a misaligned call
/// cannot be proved).
#[cfg(all(target_os = "zkvm", target_vendor = "zisk"))]
fn analyze_with_syscall(words: &[u64], len: usize, jump_dests: &mut [u64]) -> bool {
    unsafe extern "C" {
        /// `bin/zisk`: the `ziskos_jump_dest!` syscall after an alignment check.
        fn guest_zisk_jump_dest(bitmap: *mut u64, bytecode: *const u8, size: usize) -> bool;
    }
    let Some(code) = as_bytes(words).get(FRONT..) else {
        return false;
    };
    if len == 0 || jump_dests.len() != len.div_ceil(64) || code.len() < len.next_multiple_of(8) {
        return false;
    }
    // SAFETY: `jump_dests` holds `len.div_ceil(64)` words and `code` covers `len` rounded up
    // to whole words, the sizes the syscall reads and writes.
    unsafe { guest_zisk_jump_dest(jump_dests.as_mut_ptr(), code.as_ptr(), len) }
}

#[cfg(not(all(target_os = "zkvm", target_vendor = "zisk")))]
fn analyze_with_syscall(_words: &[u64], _len: usize, _jump_dests: &mut [u64]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    /// `get_valid_jump_destinations` as the spec writes it, over a set.
    fn spec_jump_dests(code: &[u8]) -> BTreeSet<u64> {
        let mut dests = BTreeSet::new();
        let mut pc = 0usize;
        while pc < code.len() {
            let op = code[pc];
            if op == 0x5b {
                dests.insert(pc as u64);
            } else if (0x60..=0x7f).contains(&op) {
                pc += usize::from(op) - 0x60 + 1;
            }
            pc += 1;
        }
        dests
    }

    fn dests(code: &Code, upto: u64) -> BTreeSet<u64> {
        (0..upto).filter(|dest| code.is_jump_dest(*dest)).collect()
    }

    #[test]
    fn push_immediates_are_skipped_and_other_immediates_are_not() {
        let cases: [(&[u8], &[u64]); 7] = [
            // PUSH1 0x5b, JUMPDEST
            (&[0x60, 0x5b, 0x5b], &[2]),
            // PUSH2 whose second immediate byte is 0x5b
            (&[0x61, 0x00, 0x5b, 0x5b], &[3]),
            // DUPN, SWAPN and EXCHANGE immediates are opcodes to the walk
            (&[0xe6, 0x5b, 0xe7, 0x5b, 0xe8, 0x5b], &[1, 3, 5]),
            // bytes that are no opcode are skipped one at a time
            (&[0xfe, 0x5b, 0x0c, 0x5b], &[1, 3]),
            // a PUSH32 cut short by the end of the code hides everything after it
            (&[0x5b, 0x7f, 0x5b, 0x5b], &[0]),
            (&[], &[]),
            (&[0x5b], &[0]),
        ];
        for (code, expected) in cases {
            let prepared = Code::new(code);
            let expected: BTreeSet<u64> = expected.iter().copied().collect();
            assert_eq!(
                dests(&prepared, code.len() as u64 + 70),
                expected,
                "{code:02x?}"
            );
            assert_eq!(spec_jump_dests(code), expected, "{code:02x?}");
        }
    }

    #[test]
    fn the_bitmap_matches_the_spec_walk_on_random_code() {
        let mut state = 0x0bad_c0de_u64;
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        for length in 0..300usize {
            // Mostly JUMPDESTs and PUSHes, so destinations hide in immediates often.
            let code: Vec<u8> = (0..length)
                .map(|_| match next() % 4 {
                    0 => 0x5b,
                    1 => 0x60 + (next() % 32) as u8,
                    _ => next() as u8,
                })
                .collect();
            let prepared = Code::new(&code);
            assert_eq!(
                dests(&prepared, length as u64 + 100),
                spec_jump_dests(&code),
                "{code:02x?}"
            );
            assert!(!prepared.is_jump_dest(u64::MAX));
        }
    }

    #[test]
    fn the_buffer_is_aligned_and_zero_padded_around_the_code() {
        let code = [0x7f; 13];
        let prepared = Code::new(&code);
        assert_eq!(prepared.len(), 13);
        assert_eq!(prepared.start() as usize % 8, 0);
        for pc in 0..13 {
            assert_eq!(prepared.byte(pc), 0x7f);
        }
        for pc in 13..13 + BACK {
            assert_eq!(prepared.byte(pc), 0, "byte {pc}");
        }
        assert_eq!(prepared.byte(usize::MAX), 0);
        assert_eq!(prepared.bytes(), &code[..]);
        let bytes = as_bytes(prepared.view().words());
        assert!(bytes.len() >= FRONT + 13 + BACK);
        assert!(bytes[..FRONT].iter().all(|byte| *byte == 0));
        assert!(Code::new(&[]).is_empty());
    }

    /// The interpreter bounds a bitmap read by the code's start: the bitmap must end at the
    /// zero `FRONT` word, in an owned code, in the arena and in the empty code.
    #[test]
    fn the_bitmap_ends_at_the_zero_front_word() {
        let codes: Vec<Vec<u8>> = [0usize, 1, 63, 64, 65, 128, 129, 300]
            .iter()
            .map(|len| (0..*len).map(|at| [0x5b, 0x60, 0xff][at % 3]).collect())
            .collect();
        let owned: Vec<Code> = codes.iter().map(|code| Code::new(code)).collect();
        let mut arena = CodeArena::default();
        let refs: Vec<CodeRef> = codes.iter().map(|code| arena.prepare(code)).collect();
        let mut views = vec![(0, CodeView::EMPTY)];
        for ((code, owned), at) in codes.iter().zip(&owned).zip(refs) {
            views.push((code.len(), owned.view()));
            views.push((code.len(), arena.view(at)));
        }
        for (len, view) in views {
            let front = view.jump_dest_words().wrapping_add(len.div_ceil(64));
            assert_eq!(front as usize, view.start() as usize - FRONT, "{len}");
            assert_eq!(view.jump_dests().len(), len.div_ceil(64), "{len}");
            // SAFETY: `front` is the first word of the view's padded copy.
            assert_eq!(unsafe { *front }, 0, "{len}");
        }
    }

    #[test]
    fn an_arena_code_reads_like_an_owned_one() {
        let mut arena = CodeArena::default();
        let mut state = 7u64;
        for length in [0usize, 1, 13, 64, 65, 300, 4_099] {
            let code: Vec<u8> = (0..length)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    match state >> 62 {
                        0 => 0x5b,
                        1 => 0x60 + (state >> 40) as u8 % 32,
                        _ => (state >> 33) as u8,
                    }
                })
                .collect();
            let owned = Code::new(&code);
            let at = arena.prepare(&code);
            let view = arena.view(at);
            assert_eq!(view.bytes(), owned.bytes());
            assert_eq!(view.start() as usize % 8, 0);
            for pc in 0..length + BACK {
                assert_eq!(view.byte(pc), owned.byte(pc), "{length} {pc}");
            }
            for dest in 0..length as u64 + 70 {
                assert_eq!(view.is_jump_dest(dest), owned.is_jump_dest(dest));
            }
        }
    }

    #[test]
    fn truncating_an_arena_reuses_its_words_without_reallocating() {
        let mut arena = CodeArena::default();
        let first = arena.prepare(&[0x5b; 100]);
        let mark = arena.mark();
        // Enough codes to fill the first chunk and start a second.
        let big = vec![0x60; 120_000];
        let mut refs = Vec::new();
        for _ in 0..5 {
            refs.push(arena.prepare(&big));
        }
        assert_eq!(arena.chunks.len(), 2);
        let pointers: Vec<*const u64> = arena.chunks.iter().map(|chunk| chunk.as_ptr()).collect();
        arena.truncate(mark);
        assert_eq!(arena.view(first).bytes(), &[0x5b; 100]);
        // A code prepared after the mark is gone; its reference reads as empty or as the new code.
        let again = arena.prepare(&[0x00, 0x5b]);
        assert_eq!(arena.view(again).bytes(), &[0x00, 0x5b]);
        assert!(arena.view(again).is_jump_dest(1));
        for _ in 0..5 {
            arena.prepare(&big);
        }
        let after: Vec<*const u64> = arena.chunks.iter().map(|chunk| chunk.as_ptr()).collect();
        assert_eq!(after, pointers, "the same chunks are filled again");
        assert!(arena.view(refs[4]).len() == 120_000);
        arena.truncate(ArenaMark { chunk: 0, used: 0 });
        assert!(arena.view(refs[4]).is_empty());
    }

    #[test]
    fn a_code_larger_than_a_chunk_gets_a_chunk_of_its_own() {
        let mut arena = CodeArena::default();
        arena.prepare(&[1, 2, 3]);
        let large = vec![0x5b; 8 * CHUNK_WORDS];
        let at = arena.prepare(&large);
        assert_eq!(arena.view(at).bytes(), &large[..]);
        assert!(arena.view(at).is_jump_dest(8 * CHUNK_WORDS as u64 - 1));
        assert_eq!(arena.chunks.len(), 2);
    }

    #[test]
    fn the_cache_prepares_a_code_once_until_it_is_truncated_away() {
        let mut cache = CodeCache::default();
        let (a, b) = (B256([0xaa; 32]), B256([0xbb; 32]));
        let first = cache.get_or_prepare(&a, &[0x60, 0x01]);
        assert_eq!(cache.get_or_prepare(&a, &[0x60, 0x01]), first);
        let mark = cache.mark();
        let second = cache.get_or_prepare(&b, &[0x5b]);
        assert_eq!(cache.get_or_prepare(&b, &[0x5b]), second);
        cache.truncate(mark);
        // `b`'s entry is gone: another hash may take its place in the list, and `b` is
        // prepared again from the bytes given.
        let c = B256([0xcc; 32]);
        let third = cache.get_or_prepare(&c, &[0x00, 0x00, 0x00]);
        assert_eq!(cache.view(third).bytes(), &[0, 0, 0]);
        let again = cache.get_or_prepare(&b, &[0x5b]);
        assert_eq!(cache.view(again).bytes(), &[0x5b]);
        assert_ne!(again, third);
        let kept = cache.get_or_prepare(&a, &[]);
        assert_eq!(kept, first);
        assert_eq!(cache.view(kept).bytes(), &[0x60, 0x01]);
    }

    #[test]
    fn codes_whose_hashes_share_a_recent_place_are_each_found_as_their_own() {
        let mut cache = CodeCache::default();
        // The same first byte, so the same place in `recent`, and different hashes.
        let a = B256([0x11; 32]);
        let mut b = a;
        b.0[31] = 0x22;
        let mut c = a;
        c.0[31] = 0x44;
        let mut absent = a;
        absent.0[1] = 0x33;
        let first = cache.get_or_prepare(&a, &[0x60, 0x01]);
        let after_a = cache.mark();
        let second = cache.get_or_prepare(&b, &[0x5b]);
        for _ in 0..2 {
            assert_eq!(cache.find(&a), Some(first));
            assert_eq!(cache.find(&b), Some(second));
            assert_eq!(cache.find(&absent), None);
        }
        // A truncation that drops none of the index's codes leaves `b` found.
        let after_b = cache.mark();
        cache.truncate(after_b);
        assert_eq!(cache.find(&b), Some(second));
        // One that drops `b`: `c` takes its words, `b` is found nowhere and `a` and `c` as
        // their own.
        cache.truncate(after_a);
        assert_eq!(cache.find(&b), None);
        let third = cache.get_or_prepare(&c, &[0x00, 0x00, 0x00]);
        assert_eq!((third.chunk, third.start), (second.chunk, second.start));
        assert_eq!(cache.find(&b), None);
        assert_eq!(cache.find(&c), Some(third));
        assert_eq!(cache.view(third).bytes(), &[0, 0, 0]);
        assert_eq!(cache.find(&a), Some(first));
    }

    #[test]
    fn the_cache_takes_codes_only_within_its_budget_and_clears_to_its_first_chunk() {
        let mut cache = CodeCache::default();
        let big = vec![0x5b; 100_000];
        let budget = 2 * 8 * CHUNK_WORDS;
        let mut kept = Vec::new();
        for index in 0..20u8 {
            let hash = B256([index; 32]);
            match cache.get_or_prepare_within(&hash, &big, budget) {
                Some(code) => kept.push((hash, code)),
                None => break,
            }
        }
        // A 100,000-byte code takes 14,069 words: four fit in a chunk, so two chunks hold
        // eight, and the ninth would need a third.
        assert_eq!(kept.len(), 8);
        assert_eq!(cache.bytes(), budget);
        assert_eq!(
            cache.get_or_prepare_within(&B256([99; 32]), &big, budget),
            None
        );
        // A code already in the cache is found whatever the budget.
        let (hash, code) = kept[3];
        assert_eq!(cache.get_or_prepare_within(&hash, &big, 0), Some(code));
        cache.clear();
        assert_eq!(cache.bytes(), 8 * CHUNK_WORDS);
        let again = cache.get_or_prepare(&hash, &[0x00]);
        assert_eq!(cache.view(again).bytes(), &[0x00]);
        let unindexed = cache.prepare_unindexed(&[0x60, 0x01]);
        assert_eq!(cache.view(unindexed).bytes(), &[0x60, 0x01]);
    }
}
