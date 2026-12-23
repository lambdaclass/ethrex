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

/// Maximum leaves processed in one stack-allocated SIMD Keccak batch inside
/// [`OrderedTrie::hash_encoded_leaves`].
const LEAF_BATCH_STACK_CAP: usize = 32;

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
        buf.clear();
        self.append_leaf_into(index, value, buf);
        NodeHash::from_encoded(buf, crypto)
    }

    /// Appends the canonical RLP-encoded leaf for `index` with payload `value` to `buf`
    /// without clearing `buf`, allowing callers to pack a chunk of leaves into one contiguous
    /// scratch buffer and hash them via [`Self::hash_encoded_leaves`].
    #[inline]
    #[allow(clippy::indexing_slicing)]
    pub fn append_leaf_into(&self, index: usize, value: &[u8], buf: &mut Vec<u8>) {
        let key = &self.keys[index];
        let partial = key.slice(self.leaf_depths[index], key.len());
        encode_leaf_into_vec(&partial, value, buf);
    }

    /// Hashes a batch of packed RLP-encoded leaves (`encoded_buf[start..end]` for each
    /// `(start, end)` in `ranges`) into `out`, using Keccak-block-bucketed SIMD batch hashing
    /// (`keccak256_batch`) when supported by `crypto` while inlining leaves `< 32` bytes
    /// identically to [`NodeHash::from_encoded`].
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn hash_encoded_leaves(
        encoded_buf: &[u8],
        ranges: &[(usize, usize)],
        out: &mut [NodeHash],
        crypto: &(impl Crypto + ?Sized),
    ) {
        assert_eq!(ranges.len(), out.len());
        if !crypto.supports_keccak256_batch() || ranges.len() < 2 {
            for (&(start, end), slot) in ranges.iter().zip(out.iter_mut()) {
                *slot = NodeHash::from_encoded(&encoded_buf[start..end], crypto);
            }
            return;
        }
        let mut offset = 0;
        while offset < ranges.len() {
            let chunk_len = (ranges.len() - offset).min(LEAF_BATCH_STACK_CAP);
            let chunk_ranges = &ranges[offset..offset + chunk_len];
            let chunk_out = &mut out[offset..offset + chunk_len];

            // Bucket `32..=1024`-byte leaves into 1-block (`<= 135`), 2-block (`136..=271`),
            // and 3..=8-block (`272..=1024`) groups so common short/medium leaves share
            // uniform block counts without `> 1024`-byte outliers triggering scalar fallback.
            let mut b1 = [0usize; LEAF_BATCH_STACK_CAP];
            let mut b1_len = 0usize;
            let mut b2 = [0usize; LEAF_BATCH_STACK_CAP];
            let mut b2_len = 0usize;
            let mut b3 = [0usize; LEAF_BATCH_STACK_CAP];
            let mut b3_len = 0usize;

            for (i, &(start, end)) in chunk_ranges.iter().enumerate() {
                let slice = &encoded_buf[start..end];
                let len = slice.len();
                if len < 32 {
                    chunk_out[i] = NodeHash::from_slice(slice);
                } else if len <= 135 {
                    b1[b1_len] = i;
                    b1_len += 1;
                } else if len <= 271 {
                    b2[b2_len] = i;
                    b2_len += 1;
                } else if len <= 1024 {
                    b3[b3_len] = i;
                    b3_len += 1;
                } else {
                    chunk_out[i] = NodeHash::Hashed(H256(crypto.keccak256(slice)));
                }
            }

            let mut slices: [&[u8]; LEAF_BATCH_STACK_CAP] = [&[]; LEAF_BATCH_STACK_CAP];
            let mut digests = [[0u8; 32]; LEAF_BATCH_STACK_CAP];
            for (bucket, blen) in [(&b1, b1_len), (&b2, b2_len), (&b3, b3_len)] {
                if blen == 0 {
                    continue;
                }
                if blen == 1 {
                    let idx = bucket[0];
                    let (start, end) = chunk_ranges[idx];
                    chunk_out[idx] =
                        NodeHash::Hashed(H256(crypto.keccak256(&encoded_buf[start..end])));
                    continue;
                }
                for (j, &idx) in bucket[..blen].iter().enumerate() {
                    let (start, end) = chunk_ranges[idx];
                    slices[j] = &encoded_buf[start..end];
                }
                crypto.keccak256_batch(&slices[..blen], &mut digests[..blen]);
                for (j, &idx) in bucket[..blen].iter().enumerate() {
                    chunk_out[idx] = NodeHash::Hashed(H256(digests[j]));
                }
            }

            offset += chunk_len;
        }
    }

    /// The root hash of the trie whose leaves have the given hashes, by index.
    ///
    /// Panics if there are fewer leaf hashes than items.
    pub fn root(&self, leaf_hashes: &[NodeHash], crypto: &(impl Crypto + ?Sized)) -> H256 {
        if self.keys.is_empty() {
            return EMPTY_TRIE_HASH;
        }
        let mut buf = Vec::with_capacity(1024);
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

    /// Encodes a branch whose children at nibble `depth` are all single leaves (no extensions
    /// and no sub-branches) directly into `out_buf`, returning `true` iff the subtrie had that
    /// exact shape. Leaves `out_buf` untouched when returning `false`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn try_encode_leaf_only_branch(
        &self,
        start: usize,
        end: usize,
        depth: usize,
        leaf_hashes: &[NodeHash],
        out_buf: &mut Vec<u8>,
    ) -> bool {
        if end - start <= 1 || end - start > 16 {
            return false;
        }
        let first = &self.keys[self.sorted[start]];
        if common_prefix_len(first, &self.keys[self.sorted[end - 1]]) > depth {
            return false;
        }
        let mut choices = BranchNode::EMPTY_CHOICES;
        let mut prev_choice = usize::MAX;
        for pos in start..end {
            let idx = self.sorted[pos];
            let choice = self.keys[idx].at(depth);
            if choice == prev_choice {
                return false;
            }
            prev_choice = choice;
            choices[choice] = NodeRef::Hash(leaf_hashes[idx]);
        }
        BranchNode::new(choices).encode_into_vec(out_buf);
        true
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
        let mut children = [(0usize, 0usize, 0usize); 16];
        let mut child_count = 0usize;
        let mut child_start = start;
        while child_start < end {
            let choice = self.keys[self.sorted[child_start]].at(depth);
            let mut child_end = child_start + 1;
            while child_end < end && self.keys[self.sorted[child_end]].at(depth) == choice {
                child_end += 1;
            }
            children[child_count] = (choice, child_start, child_end);
            child_count += 1;
            child_start = child_end;
        }

        let mut choices = BranchNode::EMPTY_CHOICES;

        if crypto.supports_keccak256_batch() && child_count >= 2 {
            buf.clear();
            let mut batched = [(0usize, 0usize, 0usize); 16];
            let mut batched_len = 0usize;
            let mut remaining = [(0usize, 0usize, 0usize); 16];
            let mut remaining_len = 0usize;

            for &(choice, cs, ce) in &children[..child_count] {
                if ce - cs == 1 {
                    choices[choice] = NodeRef::Hash(leaf_hashes[self.sorted[cs]]);
                } else {
                    let off_start = buf.len();
                    if self.try_encode_leaf_only_branch(cs, ce, depth + 1, leaf_hashes, buf) {
                        batched[batched_len] = (choice, off_start, buf.len());
                        batched_len += 1;
                    } else {
                        remaining[remaining_len] = (choice, cs, ce);
                        remaining_len += 1;
                    }
                }
            }

            if batched_len == 1 {
                let (choice, off_start, off_end) = batched[0];
                choices[choice] =
                    NodeRef::Hash(NodeHash::from_encoded(&buf[off_start..off_end], crypto));
            } else if batched_len > 1 {
                let mut hash_choices = [0usize; 16];
                let mut slices: [&[u8]; 16] = [&[]; 16];
                let mut hash_len = 0usize;
                for &(choice, off_start, off_end) in &batched[..batched_len] {
                    let slice = &buf[off_start..off_end];
                    if slice.len() < 32 {
                        choices[choice] = NodeRef::Hash(NodeHash::from_slice(slice));
                    } else {
                        hash_choices[hash_len] = choice;
                        slices[hash_len] = slice;
                        hash_len += 1;
                    }
                }
                if hash_len == 1 {
                    choices[hash_choices[0]] =
                        NodeRef::Hash(NodeHash::Hashed(H256(crypto.keccak256(slices[0]))));
                } else if hash_len > 1 {
                    let mut digests = [[0u8; 32]; 16];
                    crypto.keccak256_batch(&slices[..hash_len], &mut digests[..hash_len]);
                    for j in 0..hash_len {
                        choices[hash_choices[j]] =
                            NodeRef::Hash(NodeHash::Hashed(H256(digests[j])));
                    }
                }
            }

            for &(choice, cs, ce) in &remaining[..remaining_len] {
                choices[choice] =
                    NodeRef::Hash(self.subtrie_hash(cs, ce, depth + 1, leaf_hashes, buf, crypto));
            }
            return BranchNode::new(choices).compute_hash_no_alloc(buf, crypto);
        }

        for &(choice, cs, ce) in &children[..child_count] {
            choices[choice] =
                NodeRef::Hash(self.subtrie_hash(cs, ce, depth + 1, leaf_hashes, buf, crypto));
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

    #[derive(Debug)]
    struct ScalarOnlyCrypto;

    impl Crypto for ScalarOnlyCrypto {
        fn keccak256(&self, input: &[u8]) -> [u8; 32] {
            NativeCrypto.keccak256(input)
        }

        fn supports_keccak256_batch(&self) -> bool {
            false
        }
    }

    #[test]
    fn hash_encoded_leaves_matches_scalar_across_buckets() {
        // Cover every exact encoded-leaf bucket boundary: <32 (inlined), 32, 135, 136,
        // 271, 272, 1024, and >1024 (scalar outlier), plus intermediate sizes.
        let target_encoded_lens = [
            4usize, 15, 31, 32, 33, 64, 135, 136, 200, 271, 272, 400, 1024, 1025, 2048,
        ];
        let trie = OrderedTrie::new(target_encoded_lens.len());
        let mut values = Vec::with_capacity(target_encoded_lens.len());
        let mut packed = Vec::new();
        let mut ranges = Vec::with_capacity(target_encoded_lens.len());
        let mut probe = Vec::new();
        for (idx, &target_len) in target_encoded_lens.iter().enumerate() {
            // Find a payload length whose RLP-encoded leaf length equals `target_len`
            // (for tiny targets, fall back to empty payload).
            let mut chosen_len = 0usize;
            for cand_len in 0..=target_len {
                probe.clear();
                let cand = vec![(idx as u8).wrapping_mul(17).wrapping_add(3); cand_len];
                trie.append_leaf_into(idx, &cand, &mut probe);
                if probe.len() == target_len {
                    chosen_len = cand_len;
                    break;
                }
            }
            let val = vec![(idx as u8).wrapping_mul(17).wrapping_add(3); chosen_len];
            let start = packed.len();
            trie.append_leaf_into(idx, &val, &mut packed);
            let end = packed.len();
            if target_len >= 15 {
                assert_eq!(
                    end - start,
                    target_len,
                    "fixture must hit exact encoded leaf boundary {target_len}"
                );
            }
            ranges.push((start, end));
            values.push(val);
        }
        let mut batched = vec![NodeHash::default(); values.len()];
        OrderedTrie::hash_encoded_leaves(&packed, &ranges, &mut batched, &NativeCrypto);

        let mut scalar_buf = Vec::new();
        for (idx, val) in values.iter().enumerate() {
            let expected = trie.leaf_hash_into(idx, val, &mut scalar_buf, &ScalarOnlyCrypto);
            assert_eq!(batched[idx], expected, "leaf mismatch at idx={idx}");
        }
        assert_eq!(
            trie.root(&batched, &NativeCrypto),
            root_from_trie(&values),
            "root from batched leaves must match reference Trie"
        );
    }

    #[test]
    fn simd_root_matches_scalar_crypto_across_sizes() {
        #[cfg(not(miri))]
        let counts = [0usize, 1, 2, 15, 16, 17, 50, 127, 128, 129, 300, 1185];
        // Miri interprets tiny-keccak too slowly for 300 and 1185; 130 (extension) and 257 (3-byte key) keep every path of this safe code.
        #[cfg(miri)]
        let counts = [0usize, 1, 2, 15, 16, 17, 50, 127, 128, 129, 130, 257];
        for count in counts {
            let values: Vec<Vec<u8>> = (0..count)
                .map(|i| vec![(i % 251) as u8; 1 + (i * 53) % 600])
                .collect();
            let trie = OrderedTrie::new(count);
            let mut packed = Vec::new();
            let mut ranges = Vec::with_capacity(count);
            for (idx, val) in values.iter().enumerate() {
                let start = packed.len();
                trie.append_leaf_into(idx, val, &mut packed);
                ranges.push((start, packed.len()));
            }
            let mut batched = vec![NodeHash::default(); count];
            OrderedTrie::hash_encoded_leaves(&packed, &ranges, &mut batched, &NativeCrypto);

            let simd_root = trie.root(&batched, &NativeCrypto);
            let scalar_root = trie.root(&batched, &ScalarOnlyCrypto);
            assert_eq!(simd_root, scalar_root, "count={count}");
            assert_eq!(simd_root, root_from_trie(&values), "count={count}");
        }
    }
}
