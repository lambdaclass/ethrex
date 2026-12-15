//! Roots of ordered tries: the tries that map each index of a list, RLP-encoded, to
//! the list's item, as a block's transactions, receipts and withdrawals roots do.

use alloc::vec::Vec;
use ethereum_types::H256;
use ethrex_crypto::Crypto;
#[cfg(any(test, debug_assertions))]
use ethrex_rlp::encode::RLPEncode;

use crate::{
    EMPTY_TRIE_HASH, Nibbles, NodeHash, NodeRef, ValueRLP,
    node::{BranchNode, ExtensionNode},
    rlp::encode_leaf_into_vec,
};

/// The shape of an ordered trie with a given number of items.
///
/// The keys of an ordered trie depend only on how many items it holds, and so does
/// where each item's leaf sits. Each leaf can then be hashed on its own, by whichever
/// thread holds the item, and the root built afterwards from the leaf hashes alone.
/// Every leaf holds a whole item (a transaction, a receipt), so hashing the leaves is
/// most of the cost of a root.
pub struct OrderedTrie {
    /// The nibbles of each index's key, leaf flag included, by index.
    keys: Vec<Nibbles>,
    /// The indices, sorted by key: the order of the leaves in the trie.
    sorted: Vec<usize>,
    /// How many nibbles of each index's key the nodes above its leaf consume, by index.
    leaf_depths: Vec<usize>,
}

impl OrderedTrie {
    /// The shape of the ordered trie holding `len` items.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn new(len: usize) -> Self {
        let mut rlp_buf = [0u8; 9];
        let keys: Vec<Nibbles> = (0..len)
            .map(|index| {
                let bytes: &[u8] = if index == 0 {
                    &[0x80]
                } else if index < 128 {
                    rlp_buf[0] = index as u8;
                    &rlp_buf[..1]
                } else {
                    let be = index.to_be_bytes();
                    let first_nz = (index.leading_zeros() / 8) as usize;
                    let byte_len = be.len() - first_nz;
                    rlp_buf[0] = 0x80 + byte_len as u8;
                    rlp_buf[1..1 + byte_len].copy_from_slice(&be[first_nz..]);
                    &rlp_buf[..1 + byte_len]
                };
                #[cfg(debug_assertions)]
                debug_assert_eq!(bytes, index.encode_to_vec().as_slice());
                Nibbles::from_bytes(bytes)
            })
            .collect();
        // RLP-encoded integers `0..len` are already strictly ordered in lexicographic byte/nibble
        // order as `[1..min(len, 128), 0, 128..len]`: `1..=127` encode to `0x01..=0x7f`, `0`
        // encodes to `0x80`, and `128..` encode to `0x80 + k` followed by `k` big-endian bytes.
        let mut sorted: Vec<usize> = Vec::with_capacity(len);
        if len > 0 {
            sorted.extend(1..len.min(128));
            sorted.push(0);
            sorted.extend(128..len);
        }
        debug_assert!(
            sorted
                .windows(2)
                .all(|w| keys[w[0]].as_ref() < keys[w[1]].as_ref())
        );
        // No key is a prefix of another, so a leaf hangs from the branch where its key
        // parts from the closest of its neighbours in key order, one nibble below it.
        // A lone leaf is the root and holds its whole key.
        let mut leaf_depths = vec![0; len];
        if len > 1 {
            for position in 0..len {
                let key = &keys[sorted[position]];
                let previous = position.checked_sub(1).map_or(0, |previous| {
                    common_prefix_len(key, &keys[sorted[previous]])
                });
                let next = sorted
                    .get(position + 1)
                    .map_or(0, |next| common_prefix_len(key, &keys[*next]));
                leaf_depths[sorted[position]] = previous.max(next) + 1;
            }
        }
        Self {
            keys,
            sorted,
            leaf_depths,
        }
    }

    /// The hash of the leaf holding item `index`, with `value` its encoding.
    ///
    /// Panics if `index` is not below the number of items the shape was built for.
    pub fn leaf_hash(
        &self,
        index: usize,
        value: ValueRLP,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        self.leaf_hash_ref(index, &value, crypto)
    }

    /// Borrowing variant of [`Self::leaf_hash`] that hashes the RLP-encoded leaf directly
    /// from `value` without cloning the value bytes.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn leaf_hash_ref(
        &self,
        index: usize,
        value: &[u8],
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        let mut buf = Vec::with_capacity(64 + value.len());
        self.leaf_hash_into(index, value, &mut buf, crypto)
    }

    /// Like [`Self::leaf_hash_ref`], reusing caller-provided `buf` to eliminate per-leaf
    /// heap allocations when hashing many leaves sequentially or per Rayon worker.
    #[allow(clippy::indexing_slicing)]
    pub fn leaf_hash_into(
        &self,
        index: usize,
        value: &[u8],
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        let key = &self.keys[index];
        let partial = key.slice(self.leaf_depths[index], key.len());
        buf.clear();
        encode_leaf_into_vec(&partial, value, buf);
        NodeHash::from_encoded(buf, crypto)
    }

    /// The root hash of the trie whose leaves have the given hashes, by index.
    ///
    /// Panics if there are fewer leaf hashes than items.
    pub fn root(&self, leaf_hashes: &[NodeHash], crypto: &(impl Crypto + ?Sized)) -> H256 {
        if self.keys.is_empty() {
            return EMPTY_TRIE_HASH;
        }
        let mut buf = Vec::with_capacity(512);
        self.subtrie_hash(0, self.keys.len(), 0, leaf_hashes, &mut buf, crypto)
            .finalize(crypto)
    }

    /// The hash of the subtrie holding the leaves at sorted positions `start..end`, whose
    /// keys share their first `depth` nibbles.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn subtrie_hash(
        &self,
        start: usize,
        end: usize,
        depth: usize,
        leaf_hashes: &[NodeHash],
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        let first = &self.keys[self.sorted[start]];
        if end - start == 1 {
            return leaf_hashes[self.sorted[start]];
        }
        // The keys are sorted, so the first and the last share the prefix they all share.
        let shared = common_prefix_len(first, &self.keys[self.sorted[end - 1]]);
        if shared > depth {
            let branch = self.branch_hash(start, end, shared, leaf_hashes, buf, crypto);
            return ExtensionNode::new(first.slice(depth, shared), NodeRef::Hash(branch))
                .compute_hash_no_alloc(buf, crypto);
        }
        self.branch_hash(start, end, depth, leaf_hashes, buf, crypto)
    }

    /// The hash of the branch at nibble `depth` over the leaves at sorted positions
    /// `start..end`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn branch_hash(
        &self,
        start: usize,
        end: usize,
        depth: usize,
        leaf_hashes: &[NodeHash],
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        let mut choices = BranchNode::EMPTY_CHOICES;
        let mut child_start = start;
        while child_start < end {
            let choice = self.keys[self.sorted[child_start]].at(depth);
            let mut child_end = child_start + 1;
            while child_end < end && self.keys[self.sorted[child_end]].at(depth) == choice {
                child_end += 1;
            }
            choices[choice] = NodeRef::Hash(self.subtrie_hash(
                child_start,
                child_end,
                depth + 1,
                leaf_hashes,
                buf,
                crypto,
            ));
            child_start = child_end;
        }
        BranchNode::new(choices).compute_hash_no_alloc(buf, crypto)
    }
}

fn common_prefix_len(a: &Nibbles, b: &Nibbles) -> usize {
    a.as_ref()
        .iter()
        .zip(b.as_ref())
        .take_while(|(a, b)| a == b)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Trie;
    use ethrex_crypto::NativeCrypto;

    fn root_from_leaves(values: &[Vec<u8>]) -> H256 {
        let shape = OrderedTrie::new(values.len());
        // Hashed out of order, as threads would.
        let mut leaf_hashes = vec![NodeHash::default(); values.len()];
        for index in (0..values.len()).rev() {
            leaf_hashes[index] = shape.leaf_hash(index, values[index].clone(), &NativeCrypto);
        }
        shape.root(&leaf_hashes, &NativeCrypto)
    }

    fn root_from_trie(values: &[Vec<u8>]) -> H256 {
        Trie::compute_hash_from_unsorted_iter(
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (index.encode_to_vec(), value.clone())),
            &NativeCrypto,
        )
    }

    /// The root built from leaf hashes matches the trie built by inserting every item,
    /// for every shape an ordered trie takes: every item count up to past the 128 and
    /// 256 index boundaries where the keys change length, and around 4096 and 65536,
    /// with values large like transactions and small enough that leaves and whole
    /// branches are inlined in their parents.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "builds tries of up to 65537 items: hours under Miri, and ordered.rs is all safe code"
    )]
    fn root_from_leaf_hashes_matches_the_trie() {
        let small_values = |count: usize| -> Vec<Vec<u8>> {
            (0..count)
                .map(|index| vec![(index % 251) as u8; index % 3])
                .collect()
        };
        for count in (0..=1100).chain([4095, 4096, 4097, 65535, 65536, 65537]) {
            let values = small_values(count);
            assert_eq!(
                root_from_leaves(&values),
                root_from_trie(&values),
                "{count} items"
            );
        }
        let value_lens: [fn(usize) -> usize; 3] = [|_| 0, |_| 1, |index| 1 + (index * 37) % 700];
        for count in [1usize, 2, 3, 16, 17, 128, 129, 256, 257, 300, 1000, 4097] {
            for value_len in value_lens {
                let values: Vec<Vec<u8>> = (0..count)
                    .map(|index| vec![(index % 251) as u8; value_len(index)])
                    .collect();
                assert_eq!(
                    root_from_leaves(&values),
                    root_from_trie(&values),
                    "{count} items"
                );
            }
        }
    }

    /// A small deterministic generator (xorshift64*), so a failing case reproduces.
    struct Xorshift(u64);

    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    /// Random item counts and random values: empty, 1 to 31 bytes, where leaves and
    /// branches are inlined in their parents, and large. The root built from leaf
    /// hashes must match the trie built by inserting every item.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "400 random tries of up to 5600 items: hours under Miri, and ordered.rs is all safe code"
    )]
    fn root_from_leaf_hashes_matches_the_trie_on_random_items() {
        let mut rng = Xorshift(0x9e37_79b9_7f4a_7c15);
        for case in 0..400 {
            let count = if case % 50 == 49 {
                600 + rng.below(5000)
            } else {
                rng.below(601)
            };
            let values: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let len = match rng.below(4) {
                        0 => 0,
                        1 | 2 => 1 + rng.below(31),
                        _ => 32 + rng.below(2000),
                    };
                    (0..len).map(|_| rng.next() as u8).collect()
                })
                .collect();
            assert_eq!(
                root_from_leaves(&values),
                root_from_trie(&values),
                "case {case}: {count} items"
            );
        }
    }
}
