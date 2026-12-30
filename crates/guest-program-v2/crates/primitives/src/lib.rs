//! Primitives shared by every guest crate: 256-bit integers and the unbounded integers the
//! spec decodes, fixed-size byte strings, the bounded hash table, fixed-size chunks, strict RLP,
//! the ZisK heap's arithmetic and hex for tests.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod avl;
pub mod chunks;
pub mod fixed_bytes;
pub mod hash_table;
pub mod heap;
pub mod hex;
pub mod rlp;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod u256;
pub mod uint;

pub use fixed_bytes::{Address, B256};
pub use hash_table::{HashTable, Slot, TableKey};
pub use u256::U256;

/// `T` at an 8-aligned address. A ZisK DMA copy or compare costs more from a source that does not
/// start on a word, and a constant of a 1-aligned type lands wherever its neighbours in .rodata
/// leave it, so the ones hot paths copy or compare live in an `Aligned` static.
#[repr(C, align(8))]
pub struct Aligned<T>(pub T);

#[cfg(test)]
#[global_allocator]
static HEAP: testing::CountingAlloc = testing::CountingAlloc;
