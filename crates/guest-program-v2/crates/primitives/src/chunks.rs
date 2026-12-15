//! A stack of fixed-size chunks that are never reallocated: ZisK's bump allocator never frees,
//! so a vector grown by doubling would spend about twice its final size again. Popped chunks
//! stay allocated for the next pushes, so a stack reused across transactions or tries keeps its
//! memory instead of asking for more. The first chunk alone starts small and doubles up to the
//! chunk size, so a stack made for a few items, such as a table of one transaction's
//! authorities, spends what they take and not a whole chunk.
//!
//! [`Chunks::get`] and [`Chunks::get_mut`] check one bound and index unchecked, on this
//! invariant: every chunk below the one item `len` would go to holds `CHUNK` items, that one
//! holds `len % CHUNK`, and every chunk after it none. Items are appended only to chunk
//! `len / CHUNK`, which holds `len % CHUNK` of them, so an append leaves it full at most and
//! the item after a full chunk goes to the next one, whatever room `Vec` gave the chunk; items
//! are removed only from the chunk of the last item. So an index below `len` lies in chunk
//! `index / CHUNK`, which holds more than `index % CHUNK` items. Each change checks the part it
//! touches in debug builds ([`Chunks::tail_holds`]), and the tests check the whole of it.

use alloc::vec::Vec;
use core::mem::MaybeUninit;

pub struct Chunks<T> {
    chunks: Vec<Vec<T>>,
    len: usize,
}

const CHUNK: usize = 256;
/// The first chunk's starting size.
const FIRST: usize = 8;

impl<T> Default for Chunks<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Chunks<T> {
    pub const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Appends `value` and returns its index; `None` past `u32::MAX` items, when nothing is
    /// appended.
    pub fn push(&mut self, value: T) -> Option<u32> {
        let index = u32::try_from(self.len).ok()?;
        if let Some(chunk) = self.chunks.get_mut(self.len / CHUNK)
            && chunk.len() < chunk.capacity()
        {
            chunk.push(value);
            self.len += 1;
            debug_assert!(self.tail_holds());
            return Some(index);
        }
        self.push_growing(index, value)
    }

    /// [`Chunks::push`] of the value `make` returns, built where it is stored. A value passed to
    /// `push` is built before the chunk is chosen and then copied there whole, which ZisK runs as
    /// a DMA copy of the item's size at every push, whatever part of it the caller wrote. `make`
    /// is not called when nothing is appended.
    #[inline(always)]
    pub fn push_with(&mut self, make: impl FnOnce() -> T) -> Option<u32> {
        let index = u32::try_from(self.len).ok()?;
        if let Some(chunk) = self.chunks.get_mut(self.len / CHUNK)
            && chunk.len() < chunk.capacity()
        {
            chunk.push(make());
            self.len += 1;
            debug_assert!(self.tail_holds());
            return Some(index);
        }
        self.push_growing(index, make())
    }

    /// [`Chunks::push`] that opens a chunk or grows the first. Out of line: inlined, its
    /// allocation made every caller save registers on entry, on every push.
    #[cold]
    #[inline(never)]
    fn push_growing(&mut self, index: u32, value: T) -> Option<u32> {
        let chunk = self.len / CHUNK;
        if chunk == self.chunks.len() {
            self.chunks
                .push(Vec::with_capacity(if chunk == 0 { FIRST } else { CHUNK }));
        }
        self.chunks.get_mut(chunk)?.push(value);
        self.len += 1;
        debug_assert!(self.tail_holds());
        Some(index)
    }

    pub fn pop(&mut self) -> Option<T> {
        let last = self.len.checked_sub(1)?;
        let value = self.chunks.get_mut(last / CHUNK)?.pop()?;
        self.len = last;
        debug_assert!(self.tail_holds());
        Some(value)
    }

    pub fn last_mut(&mut self) -> Option<&mut T> {
        let last = self.len.checked_sub(1)?;
        self.chunks.get_mut(last / CHUNK)?.last_mut()
    }

    pub fn clear(&mut self) {
        self.chunks.iter_mut().for_each(Vec::clear);
        self.len = 0;
        debug_assert!(self.tail_holds());
    }

    /// Item `index`, `None` past the end. One bound checked, where the safe double lookup
    /// checks three.
    pub fn get(&self, index: u32) -> Option<&T> {
        let index = index as usize;
        if index >= self.len {
            return None;
        }
        // SAFETY: by the module's invariant, an index below `len` lies in chunk
        // `index / CHUNK`, which exists and holds more than `index % CHUNK` items.
        Some(unsafe {
            self.chunks
                .get_unchecked(index / CHUNK)
                .get_unchecked(index % CHUNK)
        })
    }

    /// [`Chunks::get`], mutable.
    pub fn get_mut(&mut self, index: u32) -> Option<&mut T> {
        let index = index as usize;
        if index >= self.len {
            return None;
        }
        // SAFETY: as in `get`.
        Some(unsafe {
            self.chunks
                .get_unchecked_mut(index / CHUNK)
                .get_unchecked_mut(index % CHUNK)
        })
    }

    /// The part of the module's invariant a push, a pop or a clear can change: the chunk item
    /// `len` would go to holds `len % CHUNK` items, the one before it is full and the one after
    /// it is empty. Checked after each change in debug builds only.
    fn tail_holds(&self) -> bool {
        let chunk = self.len / CHUNK;
        let below_full = chunk == 0
            || self
                .chunks
                .get(chunk - 1)
                .is_some_and(|items| items.len() == CHUNK);
        let this_one = match self.chunks.get(chunk) {
            Some(items) => items.len() == self.len % CHUNK,
            None => self.len.is_multiple_of(CHUNK) && chunk == self.chunks.len(),
        };
        let above_empty = self.chunks.get(chunk + 1).is_none_or(Vec::is_empty);
        below_full && this_one && above_empty
    }

    /// The items in push order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.chunks.iter().flatten()
    }

    /// Items `index..index + len` where they lie, when one chunk holds them all; `None` when
    /// they span two chunks or run past the end.
    pub fn slice(&self, index: u32, len: usize) -> Option<&[T]> {
        let index = index as usize;
        let from = index % CHUNK;
        self.chunks
            .get(index / CHUNK)?
            .get(from..from.checked_add(len)?)
    }
}

/// Where a [`crate::HashTable`] keeps its dense entries: indexed from 0 in the order pushed,
/// never moved while the store lives.
pub trait Store<T> {
    /// A store for about `capacity` items; [`Chunks`] takes no hint.
    fn with_capacity(capacity: usize) -> Self;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, index: u32) -> Option<&T>;
    fn get_mut(&mut self, index: u32) -> Option<&mut T>;
    /// Appends the item `make` returns and gives its index; `None`, with `make` not called,
    /// when nothing is appended.
    fn push_with(&mut self, make: impl FnOnce() -> T) -> Option<u32>;
    /// Appends an item `write` writes in place and gives its index. `write` returns the item it
    /// wrote, which counts only if it is the slot it was given; otherwise, or when it returns
    /// `None`, or when nothing can be appended, nothing is and the answer is `None`. The default
    /// writes into a local and pushes that, one copy more than a store with its own room.
    fn push_in_place(
        &mut self,
        write: impl for<'s> FnOnce(&'s mut MaybeUninit<T>) -> Option<&'s mut T>,
    ) -> Option<u32> {
        let mut item = MaybeUninit::uninit();
        let slot = item.as_ptr();
        let written: *const T = write(&mut item)?;
        if !core::ptr::eq(written, slot) {
            return None;
        }
        // SAFETY: `write` returned a `&mut T` to `item` itself, which safe code gets only by
        // writing the item (`MaybeUninit::write`), and unsafe code only by vouching that it is.
        self.push_with(|| unsafe { item.assume_init() })
    }
    /// Keeps the first `len` items.
    fn truncate(&mut self, len: usize);
    fn clear(&mut self);
    fn iter<'a>(&'a self) -> impl Iterator<Item = &'a T>
    where
        T: 'a;
}

impl<T> Store<T> for Chunks<T> {
    fn with_capacity(_: usize) -> Self {
        Self::new()
    }

    #[inline(always)]
    fn len(&self) -> usize {
        Chunks::len(self)
    }

    #[inline(always)]
    fn get(&self, index: u32) -> Option<&T> {
        Chunks::get(self, index)
    }

    #[inline(always)]
    fn get_mut(&mut self, index: u32) -> Option<&mut T> {
        Chunks::get_mut(self, index)
    }

    #[inline(always)]
    fn push_with(&mut self, make: impl FnOnce() -> T) -> Option<u32> {
        Chunks::push_with(self, make)
    }

    fn truncate(&mut self, len: usize) {
        while self.len() > len && self.pop().is_some() {}
    }

    fn clear(&mut self) {
        Chunks::clear(self)
    }

    fn iter<'a>(&'a self) -> impl Iterator<Item = &'a T>
    where
        T: 'a,
    {
        Chunks::iter(self)
    }
}

/// Items in one array sized up front, then, past its room, in [`Chunks`]: an item below the
/// room is one bound check and one load away, where [`Chunks`] reads its chunk's address first.
/// The array is allocated once at its full room and never grows, so nothing it holds moves; for
/// a table whose entries are counted before it is filled, such as the witness's node table.
pub struct Presized<T> {
    array: Vec<T>,
    rest: Chunks<T>,
}

impl<T> Store<T> for Presized<T> {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            array: Vec::with_capacity(capacity),
            rest: Chunks::new(),
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.array.len() + self.rest.len()
    }

    #[inline(always)]
    fn get(&self, index: u32) -> Option<&T> {
        match self.array.get(index as usize) {
            Some(item) => Some(item),
            None => self.rest_get(index),
        }
    }

    #[inline(always)]
    fn get_mut(&mut self, index: u32) -> Option<&mut T> {
        let below = self.array.len();
        match self.array.get_mut(index as usize) {
            Some(item) => Some(item),
            None => {
                let index = (index as usize).checked_sub(below)?;
                self.rest.get_mut(u32::try_from(index).ok()?)
            }
        }
    }

    #[inline(always)]
    fn push_with(&mut self, make: impl FnOnce() -> T) -> Option<u32> {
        let index = u32::try_from(self.len()).ok()?;
        // The array takes items up to its room and never past it, so it never reallocates.
        if self.rest.is_empty() && self.array.len() < self.array.capacity() {
            self.array.push(make());
            return Some(index);
        }
        self.rest.push_with(make)?;
        Some(index)
    }

    /// Into the array's next slot in place while it has room, as `push_with` would push there.
    #[inline(always)]
    fn push_in_place(
        &mut self,
        write: impl for<'s> FnOnce(&'s mut MaybeUninit<T>) -> Option<&'s mut T>,
    ) -> Option<u32> {
        let index = u32::try_from(self.len()).ok()?;
        if !(self.rest.is_empty() && self.array.len() < self.array.capacity()) {
            self.rest.push_in_place(write)?;
            return Some(index);
        }
        let len = self.array.len();
        let slot = self.array.spare_capacity_mut().first_mut()?;
        let at = slot.as_ptr();
        let written: *const T = write(slot)?;
        if !core::ptr::eq(written, at) {
            return None;
        }
        // SAFETY: the slot at `len` is written: `write` returned a `&mut T` to it, which safe code
        // gets only by writing it, and unsafe code only by vouching that it is. `len + 1` is
        // within the capacity, which had room.
        unsafe { self.array.set_len(len + 1) };
        Some(index)
    }

    fn truncate(&mut self, len: usize) {
        Store::truncate(&mut self.rest, len.saturating_sub(self.array.len()));
        self.array.truncate(len);
    }

    fn clear(&mut self) {
        self.array.clear();
        self.rest.clear();
    }

    fn iter<'a>(&'a self) -> impl Iterator<Item = &'a T>
    where
        T: 'a,
    {
        self.array.iter().chain(self.rest.iter())
    }
}

impl<T> Presized<T> {
    /// An item past the array's room.
    #[inline(always)]
    fn rest_get(&self, index: u32) -> Option<&T> {
        let index = (index as usize).checked_sub(self.array.len())?;
        self.rest.get(u32::try_from(index).ok()?)
    }
}

impl<T: Copy> Chunks<T> {
    /// Appends `values` in order, a chunk's worth of them per copy, and returns the first one's
    /// index; `None` when the last would lie past index `u32::MAX`, when nothing is appended.
    pub fn extend_from_slice(&mut self, values: &[T]) -> Option<u32> {
        let index = u32::try_from(self.len).ok()?;
        u32::try_from(self.len + values.len().saturating_sub(1)).ok()?;
        let mut rest = values;
        while !rest.is_empty() {
            let chunk = self.len / CHUNK;
            if chunk == self.chunks.len() {
                self.chunks.push(Vec::with_capacity(CHUNK));
            }
            let (head, tail) = rest.split_at((CHUNK - self.len % CHUNK).min(rest.len()));
            self.chunks.get_mut(chunk)?.extend_from_slice(head);
            self.len += head.len();
            rest = tail;
        }
        debug_assert!(self.tail_holds());
        Some(index)
    }

    /// Fills `out` with the items from `index` on, a chunk's worth per copy; `None` when they
    /// run past the end.
    pub fn copy_to(&self, index: u32, out: &mut [T]) -> Option<()> {
        let mut at = index as usize;
        if at.checked_add(out.len())? > self.len {
            return None;
        }
        let mut out = out;
        while !out.is_empty() {
            let chunk = self.chunks.get(at / CHUNK)?;
            let from = chunk.get(at % CHUNK..)?;
            let (head, tail) = out.split_at_mut(from.len().min(out.len()));
            head.copy_from_slice(from.get(..head.len())?);
            at += head.len();
            out = tail;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slice_is_given_only_within_one_chunk() {
        let mut chunks = Chunks::new();
        let values: Vec<u8> = (0..=255).cycle().take(2 * CHUNK + 10).collect();
        assert_eq!(chunks.extend_from_slice(&values), Some(0));
        assert_eq!(chunks.slice(3, 5), Some(&values[3..8]));
        assert_eq!(chunks.slice(0, CHUNK), Some(&values[..CHUNK]));
        assert_eq!(
            chunks.slice(CHUNK as u32 + 1, 7),
            Some(&values[CHUNK + 1..CHUNK + 8])
        );
        // Across a chunk boundary, and past the end.
        assert_eq!(chunks.slice(CHUNK as u32 - 2, 4), None);
        assert_eq!(chunks.slice(2 * CHUNK as u32 + 8, 3), None);
        assert_eq!(chunks.slice(5 * CHUNK as u32, 1), None);
        // Nothing once cleared.
        chunks.clear();
        assert_eq!(chunks.slice(0, 1), None);
    }

    #[test]
    fn push_with_appends_what_push_appends_across_chunk_edges() {
        let (mut by_value, mut built) = (Chunks::new(), Chunks::new());
        let mut calls = 0;
        // Through the first chunk's doublings and two chunk openings, the two mixed in turn.
        for value in 0..(2 * CHUNK as u32 + 3) {
            assert_eq!(by_value.push(value), Some(value));
            let index = if value % 3 == 0 {
                built.push(value)
            } else {
                built.push_with(|| {
                    calls += 1;
                    value
                })
            };
            assert_eq!(index, Some(value));
        }
        assert_eq!(calls, (2 * CHUNK + 3) - (2 * CHUNK + 3).div_ceil(3));
        assert!(by_value.iter().eq(built.iter()));
        assert_eq!(built.len(), 2 * CHUNK + 3);
        assert_eq!(built.get(CHUNK as u32 + 1), Some(&(CHUNK as u32 + 1)));
    }

    #[test]
    fn chunks_index_across_chunk_boundaries_without_reallocating() {
        let mut chunks = Chunks::new();
        for value in 0..(3 * CHUNK as u32 + 5) {
            assert_eq!(chunks.push(value), Some(value));
        }
        assert!(chunks.chunks.iter().all(|chunk| chunk.capacity() == CHUNK));
        assert_eq!(chunks.get(CHUNK as u32), Some(&(CHUNK as u32)));
        assert_eq!(
            chunks.get(3 * CHUNK as u32 + 4),
            Some(&(3 * CHUNK as u32 + 4))
        );
        assert_eq!(chunks.get(3 * CHUNK as u32 + 5), None);
        *chunks.get_mut(7).unwrap() = 70;
        assert_eq!(chunks.get(7), Some(&70));
        assert_eq!(chunks.len(), 3 * CHUNK + 5);
        let in_order: Vec<u32> = chunks.iter().copied().collect();
        assert_eq!(in_order.len(), 3 * CHUNK + 5);
        assert_eq!((in_order[6], in_order[7], in_order[8]), (6, 70, 8));
        assert_eq!(in_order[3 * CHUNK + 4], 3 * CHUNK as u32 + 4);
    }

    #[test]
    fn chunks_start_small_and_double_to_the_chunk_size() {
        let mut chunks = Chunks::new();
        for value in 0..3u64 {
            chunks.push(value);
        }
        assert_eq!(chunks.chunks[0].capacity(), FIRST);
        for value in 3..(CHUNK as u64 + 1) {
            chunks.push(value);
        }
        assert_eq!(chunks.chunks[0].capacity(), CHUNK);
        assert_eq!(chunks.chunks[1].capacity(), CHUNK);
        assert_eq!(chunks.get(CHUNK as u32 - 1), Some(&(CHUNK as u64 - 1)));
    }

    #[test]
    fn chunks_pop_back_across_a_boundary_and_reuse_their_chunks() {
        let mut stack = Chunks::new();
        for value in 0..(CHUNK as u32 + 2) {
            stack.push(value);
        }
        assert_eq!(stack.pop(), Some(CHUNK as u32 + 1));
        assert_eq!(stack.pop(), Some(CHUNK as u32));
        assert_eq!(stack.last_mut(), Some(&mut (CHUNK as u32 - 1)));
        assert_eq!(stack.pop(), Some(CHUNK as u32 - 1));
        // The emptied second chunk is reused, not replaced.
        for value in 0..3 {
            stack.push(100 + value);
        }
        assert_eq!(stack.chunks.len(), 2);
        assert_eq!(stack.pop(), Some(102));
        stack.clear();
        assert!(stack.is_empty());
        assert_eq!(stack.pop(), None);
        assert_eq!(stack.last_mut(), None);
        assert_eq!(stack.iter().count(), 0);
        assert_eq!(stack.push(9), Some(0));
        assert_eq!(stack.chunks.len(), 2);
    }

    /// Pushes and pops around both edges of a chunk, against a vector: every index reads back
    /// the value pushed there, whether its chunk was opened, reused or still has room.
    #[test]
    fn pushes_and_pops_around_chunk_edges_read_back_as_a_vector() {
        let mut chunks = Chunks::new();
        let mut model = Vec::new();
        let mut next = 0u32;
        for (pushes, pops) in [(CHUNK + 3, 5), (4, 0), (2, 3), (CHUNK, CHUNK + 1), (3, 0)] {
            for _ in 0..pushes {
                assert_eq!(chunks.push(next), Some(model.len() as u32));
                model.push(next);
                next += 1;
            }
            for _ in 0..pops {
                assert_eq!(chunks.pop(), model.pop());
            }
            assert_eq!(chunks.len(), model.len());
            for (index, value) in model.iter().enumerate() {
                assert_eq!(chunks.get(index as u32), Some(value), "index {index}");
            }
            assert!(chunks.iter().eq(model.iter()));
        }
    }

    #[test]
    fn slices_extend_and_copy_out_across_chunk_boundaries() {
        let mut chunks = Chunks::new();
        let first: Vec<u8> = (0..CHUNK - 3).map(|byte| byte as u8).collect();
        assert_eq!(chunks.extend_from_slice(&first), Some(0));
        // Three bytes close the first chunk and five open the second.
        let straddling = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7];
        assert_eq!(
            chunks.extend_from_slice(&straddling),
            Some(CHUNK as u32 - 3)
        );
        assert_eq!(chunks.len(), CHUNK + 5);
        assert!(chunks.chunks.iter().all(|chunk| chunk.capacity() == CHUNK));
        assert_eq!(chunks.get(CHUNK as u32 - 1), Some(&0xa2));
        assert_eq!(chunks.get(CHUNK as u32), Some(&0xa3));
        let mut out = [0u8; 8];
        assert_eq!(chunks.copy_to(CHUNK as u32 - 3, &mut out), Some(()));
        assert_eq!(out, straddling);
        let mut head = [0u8; 4];
        assert_eq!(chunks.copy_to(1, &mut head), Some(()));
        assert_eq!(head, [1, 2, 3, 4]);
        // Exactly to the end, then one past it.
        let mut tail = [0u8; 2];
        assert_eq!(chunks.copy_to(CHUNK as u32 + 3, &mut tail), Some(()));
        assert_eq!(tail, [0xa6, 0xa7]);
        let mut past = [9u8; 3];
        assert_eq!(chunks.copy_to(CHUNK as u32 + 3, &mut past), None);
        assert_eq!(chunks.copy_to(u32::MAX, &mut past), None);
        assert_eq!(chunks.copy_to(CHUNK as u32 + 5, &mut []), Some(()));
        // A slice that ends a chunk exactly leaves the next push to open a new one.
        let mut exact = Chunks::new();
        assert_eq!(exact.extend_from_slice(&[7u8; CHUNK]), Some(0));
        assert_eq!(exact.chunks.len(), 1);
        assert_eq!(exact.extend_from_slice(&[]), Some(CHUNK as u32));
        assert_eq!(exact.chunks.len(), 1);
        assert_eq!(exact.push(8), Some(CHUNK as u32));
        assert_eq!(exact.chunks.len(), 2);
        // Three whole chunks and a bit in one call, after a reuse of cleared chunks.
        exact.clear();
        let long: Vec<u8> = (0..3 * CHUNK + 1).map(|byte| (byte % 251) as u8).collect();
        assert_eq!(exact.extend_from_slice(&long), Some(0));
        assert_eq!(exact.chunks.len(), 4);
        let mut back = vec![0u8; long.len()];
        assert_eq!(exact.copy_to(0, &mut back), Some(()));
        assert_eq!(back, long);
        assert!(exact.iter().copied().eq(long.iter().copied()));
    }

    #[test]
    fn slices_past_the_last_index_append_nothing() {
        let mut chunks = Chunks::<u8>::new();
        chunks.len = u32::MAX as usize - 1;
        assert_eq!(chunks.extend_from_slice(&[1, 2, 3]), None);
        assert_eq!(chunks.len(), u32::MAX as usize - 1);
        chunks.len = u32::MAX as usize + 1;
        assert_eq!(chunks.extend_from_slice(&[]), None);
    }

    /// The whole of the module's invariant, which `get` and `get_mut` index unchecked on.
    fn holds<T>(chunks: &Chunks<T>) -> bool {
        let full = chunks.len / CHUNK;
        chunks.chunks.iter().enumerate().all(|(at, items)| {
            items.len()
                == match at.cmp(&full) {
                    core::cmp::Ordering::Less => CHUNK,
                    core::cmp::Ordering::Equal => chunks.len % CHUNK,
                    core::cmp::Ordering::Greater => 0,
                }
        }) && full <= chunks.chunks.len()
            && (chunks.len.is_multiple_of(CHUNK) || full < chunks.chunks.len())
    }

    /// Every index below the length reads, and writes, the model's item; every other reads
    /// nothing.
    fn reads_as(chunks: &mut Chunks<u32>, model: &[u32]) {
        for (index, value) in model.iter().enumerate() {
            assert_eq!(chunks.get(index as u32), Some(value), "index {index}");
            assert_eq!(chunks.get_mut(index as u32).copied(), Some(*value));
        }
        for past in [
            model.len(),
            model.len() + 1,
            model.len() + CHUNK,
            u32::MAX as usize,
        ] {
            assert_eq!(chunks.get(past as u32), None, "past {past}");
            assert_eq!(chunks.get_mut(past as u32), None);
        }
    }

    /// Random pushes, built pushes, pops, slices and clears, against a vector: after each, the
    /// invariant holds and every index reads back the model's item, through the first chunk's
    /// doublings, chunk openings, reuses of emptied chunks and slices across chunk edges.
    #[test]
    fn every_change_keeps_the_invariant_the_unchecked_lookups_rest_on() {
        let mut chunks = Chunks::new();
        let mut model: Vec<u32> = Vec::new();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut value = 0u32;
        for step in 0..4000 {
            let roll = next() % 100;
            match roll {
                0..40 => {
                    assert_eq!(chunks.push(value), Some(model.len() as u32));
                    model.push(value);
                    value += 1;
                }
                40..55 => {
                    assert_eq!(chunks.push_with(|| value), Some(model.len() as u32));
                    model.push(value);
                    value += 1;
                }
                55..80 => {
                    for _ in 0..next() % 40 {
                        assert_eq!(chunks.pop(), model.pop());
                    }
                }
                80..99 => {
                    let len = (next() % (2 * CHUNK as u64 + 3)) as usize;
                    let slice: Vec<u32> = (value..value + len as u32).collect();
                    assert_eq!(chunks.extend_from_slice(&slice), Some(model.len() as u32));
                    model.extend_from_slice(&slice);
                    value += len as u32;
                }
                _ => {
                    chunks.clear();
                    model.clear();
                }
            }
            assert_eq!(chunks.len(), model.len(), "step {step}");
            assert!(holds(&chunks), "step {step}");
            assert!(chunks.tail_holds(), "step {step}");
            if step % 50 == 0 {
                reads_as(&mut chunks, &model);
            }
        }
        reads_as(&mut chunks, &model);
        assert!(
            chunks.chunks.len() > 3,
            "the sequence reaches several chunks"
        );
    }

    /// A chunk whose vector has room past `CHUNK` items, as `Vec` is allowed to give, still holds
    /// `CHUNK` items at most: the item after it goes to the next chunk, and every index reads
    /// back.
    #[test]
    fn a_chunk_with_room_past_the_chunk_size_still_takes_only_the_chunk_size() {
        let mut chunks = Chunks::new();
        let mut model = Vec::new();
        for value in 0..CHUNK as u32 {
            chunks.push(value);
            model.push(value);
        }
        chunks.chunks.push(Vec::with_capacity(3 * CHUNK));
        for value in CHUNK as u32..(3 * CHUNK + 5) as u32 {
            assert_eq!(chunks.push(value), Some(value));
            model.push(value);
        }
        assert!(holds(&chunks));
        assert_eq!(chunks.chunks[1].len(), CHUNK);
        assert_eq!(chunks.chunks.len(), 4);
        reads_as(&mut chunks, &model);
    }

    /// A presized store reads, writes and numbers its items as a vector does, in its array and
    /// past it, through clears, and never moves the array's items.
    #[test]
    fn a_presized_store_numbers_its_items_as_a_vector_in_its_array_and_past_it() {
        for room in [0usize, 1, 7, 300] {
            let mut store: Presized<u32> = Store::with_capacity(room);
            let array_start = store.array.as_ptr();
            let mut model: Vec<u32> = Vec::new();
            for round in 0..3u32 {
                let count = room + 2 * CHUNK + 5 - round as usize;
                for value in 0..count as u32 {
                    let item = 1000 * round + value;
                    assert_eq!(store.push_with(|| item), Some(model.len() as u32));
                    model.push(item);
                }
                assert_eq!(Store::len(&store), model.len());
                assert_eq!(store.array.len(), room.min(model.len()));
                assert_eq!(store.array.as_ptr(), array_start, "the array never moves");
                for (index, value) in model.iter().enumerate() {
                    assert_eq!(
                        Store::get(&store, index as u32),
                        Some(value),
                        "room {room} index {index}"
                    );
                }
                for past in [model.len(), model.len() + 1, u32::MAX as usize] {
                    assert_eq!(Store::get(&store, past as u32), None);
                    assert_eq!(Store::get_mut(&mut store, past as u32), None);
                }
                // A write through get_mut lands on the item read back, on both sides of the room.
                for index in [0, room.saturating_sub(1), room, room + 1, model.len() - 1] {
                    if let Some(item) = Store::get_mut(&mut store, index as u32) {
                        *item += 1;
                        model[index] += 1;
                    }
                }
                assert!(Store::iter(&store).eq(model.iter()));
                Store::clear(&mut store);
                model.clear();
                assert_eq!(Store::len(&store), 0);
                assert_eq!(Store::get(&store, 0), None);
            }
        }
    }
}
