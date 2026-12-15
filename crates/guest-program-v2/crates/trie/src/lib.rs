//! Merkle Patricia tries: the witness index, trie decoding at the spec's decode points, reads
//! over the decoded tries and the witness-backed pre-state, the post-state root from the block
//! diff, and the sorted-key root builder for the tries the guest builds from scratch
//! (transactions, withdrawals, receipts).
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod decode;
pub mod node;
pub mod post_state;
pub mod root_builder;
pub mod state;
pub mod witness;

pub use decode::{DecodeError, TrieKind, Tries};
pub use node::{
    Arena, Child, Nibbles, Node, NodeId, NodeKind, Placeholder, ReadError, compact_to_nibbles,
};
pub use post_state::BlockDiff;
pub use root_builder::{EMPTY_TRIE_ROOT, IndexKey, IndexLeaves, STREAMED_VALUE, index_root, root};
pub use state::{Account, StateError, WitnessState, decode_account, decode_storage_value};
pub use witness::{WitnessBounds, WitnessIndex};

#[cfg(test)]
#[global_allocator]
static HEAP: primitives::testing::CountingAlloc = primitives::testing::CountingAlloc;
