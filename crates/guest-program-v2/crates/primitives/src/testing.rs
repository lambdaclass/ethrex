//! Test support for the index tables' memory (feature `test-support`): a global allocator that
//! counts what each thread spends the way ZisK's bump allocator spends it, and the check each
//! table's `index_table_leaves_` test runs. A test binary installs the allocator with
//! `#[global_allocator] static HEAP: CountingAlloc = CountingAlloc;`.

extern crate std;

use alloc::vec::Vec;
use core::fmt::Debug;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use crate::hash_table::{HashTable, MIN_SLOTS, Slot, TableKey};

pub struct CountingAlloc;

std::thread_local! {
    static SPENT: Cell<usize> = const { Cell::new(0) };
}

fn spend(bytes: usize) {
    let _ = SPENT.try_with(|spent| spent.set(spent.get() + bytes));
}

// SAFETY: every call is forwarded to the system allocator unchanged; only a count is kept.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        spend(layout.size());
        // SAFETY: the caller's contract is the system allocator's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        spend(layout.size());
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        spend(new_size);
        // SAFETY: as above.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// The heap this thread has spent: every allocation and reallocation adds its size, and
/// nothing is given back.
pub fn spent() -> usize {
    SPENT.with(Cell::get)
}

fn inverse_of_odd(a: u64) -> u64 {
    let mut inverse = a;
    for _ in 0..6 {
        inverse = inverse.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inverse)));
    }
    inverse
}

/// The fold a key needs for the table's mix to take it to `mixed`: the inverse of the mix.
/// Keys folding to `unmix(0)`, `unmix(1)`, ... have home slots of their own at every size, so
/// none overflows, and keys of one fold share a home at every size.
pub fn unmix(mixed: u64) -> u64 {
    let folded = mixed
        .rotate_right(32)
        .wrapping_mul(inverse_of_odd(crate::hash_table::MIX_MULTIPLIER));
    // `x ^ (x >> 29)` undone: its top 29 bits are x's, and each later run of 29 follows.
    folded ^ (folded >> 29) ^ (folded >> 58)
}

/// What a table grown from its smallest size spent beyond one presized for the same keys, and
/// what its dead slots may hold: the slot's width for each slot of the arrays it grew out of.
#[derive(Debug)]
pub struct Leftover {
    pub left: usize,
    pub dead_slots: usize,
    pub bound: usize,
}

/// Inserts `keys` with `value(i)` for the `i`-th into a table from its smallest size and into
/// one presized for them, which must both end at `slots` slots, and returns what the grown one
/// left. After every growth every key so far maps to its value and no key of `absent` is there.
pub fn grown_out_slots<K, V, S>(
    keys: &[K],
    value: impl Fn(usize) -> V,
    absent: &[K],
    slots: usize,
) -> Leftover
where
    K: TableKey + Copy + Debug,
    V: Copy + PartialEq + Debug,
    S: Slot,
{
    let fill = |presized: usize| {
        let before = spent();
        let mut table: HashTable<K, V, S> = HashTable::with_capacity(presized);
        let mut capacity = table.capacity();
        for (i, key) in keys.iter().enumerate() {
            table.insert(*key, value(i));
            if table.capacity() != capacity {
                capacity = table.capacity();
                all_found(&table, keys.get(..=i).unwrap_or_default(), &value, absent);
            }
        }
        let spent = spent() - before;
        all_found(&table, keys, &value, absent);
        assert_eq!(table.capacity() * 2, slots, "{} keys", keys.len());
        spent
    };
    let grown = fill(0);
    let presized = fill(slots / 2);
    assert!(grown > 0, "the counting allocator is not this binary's");
    assert!(grown >= presized, "{grown} < {presized}");
    let dead_slots = slots - MIN_SLOTS;
    Leftover {
        left: grown - presized,
        dead_slots,
        bound: size_of::<S>() * dead_slots,
    }
}

fn all_found<K, V, S>(
    table: &HashTable<K, V, S>,
    keys: &[K],
    value: impl Fn(usize) -> V,
    absent: &[K],
) where
    K: TableKey + Copy + Debug,
    V: Copy + PartialEq + Debug,
    S: Slot,
{
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(table.get(key), Some(&value(i)), "key {i} of {}", keys.len());
    }
    let present: Vec<&K> = absent
        .iter()
        .filter(|key| table.get(key).is_some())
        .collect();
    assert!(present.is_empty(), "absent keys found: {present:?}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counting_allocator_counts_this_threads_allocations_and_reallocations() {
        let before = spent();
        let mut bytes: Vec<u8> = Vec::with_capacity(100);
        bytes.extend_from_slice(&[1; 100]);
        bytes.reserve_exact(400);
        assert_eq!(spent() - before, 100 + 500);
        drop(bytes);
        assert_eq!(spent() - before, 600, "a free gives nothing back");
        // Another thread's allocations are its own.
        let other = std::thread::spawn(|| {
            let before = spent();
            let capacity = Vec::<u8>::with_capacity(1 << 20).capacity();
            (capacity, spent() - before)
        });
        let after_spawn = spent();
        assert_eq!(other.join().ok(), Some((1 << 20, 1 << 20)));
        assert_eq!(spent(), after_spawn);
    }
}
