//! `hash_tree_root(NewPayloadRequest)` (`stateless.py:compute_new_payload_request_root`, with
//! remerkleable 0.1.31's progressive merkleization).
//!
//! Amsterdam's `NewPayloadRequest` (schema 0x1501) is a progressive container
//! whose `versioned_hashes` are a `List[Bytes32, 4096]`, merkleized at the depth of its limit.
//! `ExecutionPayload` and `ExecutionRequests` are progressive containers (EIP-7495) and every
//! list in them is a progressive list (EIP-7916): the chunks fill subtrees of 1, 4, 16, ...
//! leaves, each the left child of a node whose right child holds the rest (remerkleable
//! `subtree_fill_progressive`), and the length or the active-field bitvector is mixed in at the
//! top. The Electra/Fulu request (schema 0x1401) is eth-act's `NewPayloadRequestElectraFulu`, a
//! plain container whose versioned hashes are a progressive list, over the payload's first 17
//! fields and the first three request lists (`stateless-validator-common` v0.18.1).

use core::mem::MaybeUninit;

use crypto::Crypto;
use crypto::parts::Sha256PairConstants;
use primitives::B256;

use crate::decode::{
    BUILDER_DEPOSIT_REQUEST_FIELDS, BUILDER_EXIT_REQUEST_FIELDS, CONSOLIDATION_REQUEST_FIELDS,
    DEPOSIT_REQUEST_FIELDS, ExecutionPayload, ExecutionRequests, FixedList,
    MAX_BLOB_COMMITMENTS_PER_BLOCK, MAX_EXTRA_DATA_BYTES, NewPayloadRequest, PayloadFork, VarList,
    WITHDRAWAL_FIELDS, WITHDRAWAL_REQUEST_FIELDS,
};

/// `ExecutionPayloadV4` and `ExecutionRequestsGloas`; V3 and Electra/Fulu are their prefixes.
const EXECUTION_PAYLOAD_FIELDS: usize = 19;
const EXECUTION_REQUESTS_FIELDS: usize = 5;
const EXECUTION_PAYLOAD_V3_FIELDS: usize = 17;
const EXECUTION_REQUESTS_ELECTRA_FULU_FIELDS: usize = 3;

/// Every tree over a `usize` count of chunks is at most 64 levels deep.
const ZERO_HASHES: usize = 65;

pub fn new_payload_request_root<C: Crypto>(request: &NewPayloadRequest<'_>, crypto: &C) -> B256 {
    crypto::profile_scope!(HashTreeRoot);
    let mut merkle = Merkleizer::new(crypto);
    let payload = merkle.execution_payload(&request.execution_payload, request.fork);
    let count = request.versioned_hashes.len();
    let hash = |_: &mut Merkleizer<'_, C>, index| {
        request
            .versioned_hashes
            .get(index)
            .map_or(B256::ZERO, |hash| B256(*hash))
    };
    let versioned_hashes = match request.fork {
        PayloadFork::Gloas => merkle.list(count, MAX_BLOB_COMMITMENTS_PER_BLOCK, &hash),
        PayloadFork::ElectraFulu => merkle.progressive_list(count, &hash),
    };
    let requests = merkle.execution_requests(&request.execution_requests, request.fork);
    let fields = [
        payload,
        versioned_hashes,
        request.parent_beacon_block_root,
        requests,
    ];
    match request.fork {
        PayloadFork::Gloas => merkle.progressive_container(&fields),
        PayloadFork::ElectraFulu => merkle.container(&fields),
    }
}

/// A chunk or a node's hash as the little-endian words of its 32 bytes: two side by side are the
/// 8-aligned 64-byte block [`Crypto::sha256_pair`] hashes, and its digest takes their place.
type Node = [u64; 4];

/// Room for the nodes of one tree still waiting for a right sibling: at most one per level up to
/// the deepest, plus the zero subtree that pads the last of them.
const FRONTIER: usize = ZERO_HASHES + 1;

/// Byte subtrees up to this depth, 16 chunks, are hashed level by level in one buffer on the
/// stack: a transaction's first three progressive levels (21 chunks, 672 bytes) take no frontier.
const FLAT_DEPTH: usize = 4;
const FLAT_NODES: usize = 1 << FLAT_DEPTH;

/// A tree being merkleized left to right: the roots of its complete subtrees so far, the largest
/// first, so the last two, when they are siblings, sit side by side as one block.
struct Frontier {
    /// Written below `len` only. Left uninitialized: zeroed, they cost a DMA memset per node, 66
    /// for every subtree, and each transaction's bytes make at least one.
    nodes: [MaybeUninit<Node>; FRONTIER],
    levels: [usize; FRONTIER],
    len: usize,
}

impl Frontier {
    fn new() -> Self {
        Self {
            nodes: [MaybeUninit::uninit(); FRONTIER],
            levels: [0; FRONTIER],
            len: 0,
        }
    }

    /// Writes the node and level at `len`; false when the frontier is full.
    fn put(&mut self, node: Node, level: usize) -> bool {
        let (Some(slot), Some(slot_level)) =
            (self.nodes.get_mut(self.len), self.levels.get_mut(self.len))
        else {
            return false;
        };
        slot.write(node);
        *slot_level = level;
        self.len += 1;
        true
    }

    /// The first node, if any.
    fn first(&self) -> Option<&Node> {
        if self.len == 0 {
            return None;
        }
        let node = self.nodes.first()?;
        // SAFETY: below `len`, so written by `put` or `join`.
        Some(unsafe { node.assume_init_ref() })
    }

    /// The level of the last node, if any.
    fn top(&self) -> Option<usize> {
        self.len
            .checked_sub(1)
            .and_then(|last| self.levels.get(last))
            .copied()
    }

    /// The level of the node before the last, if any.
    fn below_top(&self) -> Option<usize> {
        self.len
            .checked_sub(2)
            .and_then(|index| self.levels.get(index))
            .copied()
    }
}

/// Read from the ELF's read-only data, which costs ZisK less than a copy in RAM would.
static SHA256_PAIR: Sha256PairConstants = Sha256PairConstants::NEW;

struct Merkleizer<'c, C> {
    crypto: &'c C,
    /// [`SHA256_PAIR`], which every pair hash finds through the register holding `self`.
    sha256: &'static Sha256PairConstants,
    /// `zero_hashes[d]` is the root of a depth-`d` tree of zero chunks, filled on demand.
    zero_hashes: [B256; ZERO_HASHES],
    zero_hashes_known: usize,
}

/// One load reaches 2047 bytes past `self`; `sha256` past that would cost each hash a second
/// base.
const _: () = assert!(
    core::mem::offset_of!(Merkleizer<'static, ()>, sha256)
        + core::mem::size_of::<&Sha256PairConstants>()
        <= 2048
);

impl<'c, C: Crypto> Merkleizer<'c, C> {
    fn new(crypto: &'c C) -> Self {
        Self {
            crypto,
            sha256: &SHA256_PAIR,
            zero_hashes: [B256::ZERO; ZERO_HASHES],
            zero_hashes_known: 1,
        }
    }

    fn hash(&self, left: &B256, right: &B256) -> B256 {
        let (left, right) = (node_of(left), node_of(right));
        let block = [
            left[0], left[1], left[2], left[3], right[0], right[1], right[2], right[3],
        ];
        hash_of(&self.crypto.sha256_pair(&block, self.sha256))
    }

    /// Adds a subtree root at `level` and joins every pair of siblings it completes.
    fn push(&self, frontier: &mut Frontier, node: Node, level: usize) {
        if !frontier.put(node, level) {
            return;
        }
        while frontier.len >= 2 && frontier.top() == frontier.below_top() {
            self.join(frontier);
        }
    }

    /// Replaces the last two nodes, siblings, with their parent, hashed where they lie.
    fn join(&self, frontier: &mut Frontier) {
        let Some(first) = frontier.len.checked_sub(2) else {
            return;
        };
        let Some(pair) = frontier.nodes.get(first..frontier.len) else {
            return;
        };
        // SAFETY: both nodes are below `len`, so written, and two adjacent `MaybeUninit<Node>`
        // have the size and alignment of `[u64; 8]`. An `Option` around the block would cost
        // every join a null test.
        let block = unsafe { &*pair.as_ptr().cast::<[u64; 8]>() };
        let parent = self.crypto.sha256_pair(block, self.sha256);
        if let (Some(slot), Some(level)) = (
            frontier.nodes.get_mut(first),
            frontier.levels.get_mut(first),
        ) {
            slot.write(parent);
            *level += 1;
        }
        frontier.len = first + 1;
    }

    /// The root of the depth-`depth` tree whose leaves the frontier holds so far, zero-padded:
    /// each last node is joined with the zero subtree of its level until one root is left.
    fn finish(&mut self, frontier: &mut Frontier, depth: usize) -> B256 {
        while let Some(level) = frontier.top() {
            if frontier.len == 1 && level >= depth {
                break;
            }
            if frontier.below_top() != Some(level) {
                let zero = node_of(&self.zero(level));
                if !frontier.put(zero, level) {
                    break;
                }
            }
            self.join(frontier);
        }
        match frontier.first() {
            None => self.zero(depth),
            Some(node) => hash_of(node),
        }
    }

    fn zero(&mut self, depth: usize) -> B256 {
        while self.zero_hashes_known <= depth && self.zero_hashes_known < ZERO_HASHES {
            let below = self.zero_hashes_known - 1;
            let Some(&child) = self.zero_hashes.get(below) else {
                break;
            };
            let parent = self.hash(&child, &child);
            let Some(slot) = self.zero_hashes.get_mut(below + 1) else {
                break;
            };
            *slot = parent;
            self.zero_hashes_known += 1;
        }
        if let Some(hash) = self.zero_hashes.get(depth) {
            return *hash;
        }
        // Deeper than any tree this module builds; computed without the table.
        let mut hash = self.zero_hashes[ZERO_HASHES - 1];
        for _ in ZERO_HASHES - 1..depth {
            hash = self.hash(&hash, &hash);
        }
        hash
    }

    /// The root of a depth-`depth` tree whose leaves are `leaf(first..first + count)`
    /// followed by zero chunks; `count` is at most `2^depth`.
    fn subtree<F>(&mut self, first: usize, count: usize, depth: usize, leaf: &F) -> B256
    where
        F: Fn(&mut Self, usize) -> B256,
    {
        let mut frontier = Frontier::new();
        for index in 0..count.min(width(depth)) {
            let value = leaf(self, first.saturating_add(index));
            self.push(&mut frontier, node_of(&value), 0);
        }
        self.finish(&mut frontier, depth)
    }

    /// [`Merkleizer::subtree`] over chunks `first..first + count` of `bytes`, zero-padded past
    /// their end. A tree of up to 16 chunks is hashed in one buffer
    /// ([`Merkleizer::flat_byte_subtree`]); a deeper one takes them 16 at a time.
    fn byte_subtree(&mut self, bytes: &[u8], first: usize, count: usize, depth: usize) -> B256 {
        if depth == 0 && count > 0 {
            return chunk(bytes, first);
        }
        if depth <= FLAT_DEPTH {
            return hash_of(&self.flat_byte_subtree(bytes, first, count, depth));
        }
        self.deep_byte_subtree(bytes, first, count, depth)
    }

    /// [`Merkleizer::byte_subtree`] deeper than [`FLAT_DEPTH`]: each 16 chunks are one flat
    /// subtree whose root joins the frontier at its level, the last group zero-padded like any
    /// other. Out of line, so the frontier's frame stays out of the shallow trees' callers.
    #[inline(never)]
    fn deep_byte_subtree(
        &mut self,
        bytes: &[u8],
        first: usize,
        count: usize,
        depth: usize,
    ) -> B256 {
        let mut frontier = Frontier::new();
        let count = count.min(width(depth));
        let mut index = 0;
        while index < count {
            let here = (count - index).min(FLAT_NODES);
            let root = self.flat_byte_subtree(bytes, first.saturating_add(index), here, FLAT_DEPTH);
            self.push(&mut frontier, root, FLAT_DEPTH);
            index += here;
        }
        self.finish(&mut frontier, depth)
    }

    /// The root of a depth-`depth` tree (at most [`FLAT_DEPTH`]) over chunks
    /// `first..first + count` of `bytes`, zero-padded. The chunks are copied into one buffer and
    /// each level is hashed where it lies, the parent of nodes `2i` and `2i + 1` written over
    /// node `i`; an odd last node is paired with the zero subtree of its level, so the hashes are
    /// the frontier's.
    fn flat_byte_subtree(
        &mut self,
        bytes: &[u8],
        first: usize,
        count: usize,
        depth: usize,
    ) -> Node {
        let count = count.min(width(depth)).min(FLAT_NODES);
        if count == 0 {
            return node_of(&self.zero(depth));
        }
        let mut words = [0u64; 4 * FLAT_NODES];
        let span = first
            .checked_mul(32)
            .and_then(|start| bytes.get(start..))
            .unwrap_or_default();
        let span = span.get(..count * 32).unwrap_or(span);
        // SAFETY: the view covers exactly the 512 bytes of `words`, which are initialized; a
        // `u8` has alignment 1, any byte pattern is a valid `u64`, and the view is dropped before
        // `words` is read.
        let view = unsafe {
            core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), 8 * words.len())
        };
        if let Some(head) = view.get_mut(..span.len()) {
            head.copy_from_slice(span);
        }
        // The buffer holds the bytes in memory order; each word is little-endian (a no-op on
        // ZisK and every little-endian host).
        for word in words.iter_mut().take(count * 4) {
            *word = u64::from_le(*word);
        }
        let mut len = count;
        for level in 0..depth {
            if len % 2 == 1 {
                let zero = node_of(&self.zero(level));
                if let Some(node) = words.as_chunks_mut::<4>().0.get_mut(len) {
                    *node = zero;
                }
                len += 1;
            }
            for index in 0..len / 2 {
                let Some(block) = words.as_chunks::<8>().0.get(index) else {
                    break;
                };
                let parent = self.crypto.sha256_pair(block, self.sha256);
                if let Some(node) = words.as_chunks_mut::<4>().0.get_mut(index) {
                    *node = parent;
                }
            }
            len /= 2;
        }
        let [root0, root1, root2, root3, ..] = words;
        [root0, root1, root2, root3]
    }

    /// The progressive merkleization of `leaf(0..count)`: the zero chunk when empty.
    fn progressive<F>(&mut self, count: usize, leaf: &F) -> B256
    where
        F: Fn(&mut Self, usize) -> B256,
    {
        self.progressive_level(0, count, 0, leaf)
    }

    fn progressive_level<F>(
        &mut self,
        first: usize,
        remaining: usize,
        depth: usize,
        leaf: &F,
    ) -> B256
    where
        F: Fn(&mut Self, usize) -> B256,
    {
        if remaining == 0 {
            return B256::ZERO;
        }
        let here = remaining.min(width(depth));
        let left = self.subtree(first, here, depth, leaf);
        let right = self.progressive_level(
            first.saturating_add(here),
            remaining - here,
            depth.saturating_add(2),
            leaf,
        );
        self.hash(&left, &right)
    }

    /// A list of at most `limit` elements: its elements' roots in a tree as deep as `limit`
    /// takes, with the count mixed in. The decoder holds `count` to the limit.
    fn list<F>(&mut self, count: usize, limit: usize, leaf: &F) -> B256
    where
        F: Fn(&mut Self, usize) -> B256,
    {
        let root = self.subtree(0, count, depth_for(limit), leaf);
        self.hash(&root, &length_chunk(count))
    }

    /// A progressive list: its elements' roots (or packed chunks) with the count mixed in.
    fn progressive_list<F>(&mut self, count: usize, leaf: &F) -> B256
    where
        F: Fn(&mut Self, usize) -> B256,
    {
        let root = self.progressive(count, leaf);
        self.hash(&root, &length_chunk(count))
    }

    /// [`Merkleizer::progressive_level`] over the chunks of `bytes`, with the length mixed in.
    /// The levels are folded from the last: each level's subtree root goes into the left half of
    /// one block whose right half holds the root of everything after it (the zero chunk past the
    /// last level), and the pair's hash is written back into the right half.
    fn progressive_byte_list(&mut self, bytes: &[u8]) -> B256 {
        let chunks = bytes.len().div_ceil(32);
        // The levels hold 1, 4, 16, ... chunks; `first` ends at the first chunk of the last.
        let (mut levels, mut first, mut covered) = (0usize, 0usize, 0usize);
        while covered < chunks {
            first = covered;
            covered = covered.saturating_add(width(levels.saturating_mul(2)));
            levels += 1;
        }
        let mut pair = [0u64; 8];
        for level in (0..levels).rev() {
            let depth = level.saturating_mul(2);
            let here = (chunks - first).min(width(depth));
            let root = node_of(&self.byte_subtree(bytes, first, here, depth));
            let (left, _) = pair.split_at_mut(4);
            left.copy_from_slice(&root);
            let parent = self.crypto.sha256_pair(&pair, self.sha256);
            let (_, right) = pair.split_at_mut(4);
            right.copy_from_slice(&parent);
            if let Some(below) = level.checked_sub(1) {
                first = first.saturating_sub(width(below.saturating_mul(2)));
            }
        }
        let (left, right) = pair.split_at_mut(4);
        left.copy_from_slice(right);
        right.copy_from_slice(&node_of(&length_chunk(bytes.len())));
        hash_of(&self.crypto.sha256_pair(&pair, self.sha256))
    }

    fn progressive_container(&mut self, fields: &[B256]) -> B256 {
        let root = self.progressive(fields.len(), &|_, index| leaf_at(fields, index));
        self.hash(&root, &active_fields(fields.len()))
    }

    fn container(&mut self, fields: &[B256]) -> B256 {
        self.subtree(0, fields.len(), depth_for(fields.len()), &|_, index| {
            leaf_at(fields, index)
        })
    }

    /// A byte vector, or a uint64 as its little-endian bytes: its chunks, zero-padded.
    fn byte_vector(&mut self, bytes: &[u8]) -> B256 {
        let chunks = bytes.len().div_ceil(32);
        self.byte_subtree(bytes, 0, chunks, depth_for(chunks))
    }

    /// A container whose fields are all uint64s and byte vectors, of the given sizes.
    fn fixed_container(&mut self, element: &[u8], field_sizes: &[usize]) -> B256 {
        let mut roots = [B256::ZERO; 8];
        let mut rest = element;
        for (root, &size) in roots.iter_mut().zip(field_sizes) {
            let (field, tail) = rest.split_at_checked(size).unwrap_or((rest, &[]));
            *root = self.byte_vector(field);
            rest = tail;
        }
        let fields = roots.get(..field_sizes.len()).unwrap_or(&roots);
        self.container(fields)
    }

    fn fixed_list<const N: usize>(
        &mut self,
        list: &FixedList<'_, N>,
        field_sizes: &[usize],
    ) -> B256 {
        self.progressive_list(list.len(), &|merkle, index| {
            list.get(index).map_or(B256::ZERO, |element| {
                merkle.fixed_container(element, field_sizes)
            })
        })
    }

    fn transactions(&mut self, transactions: &VarList<'_>) -> B256 {
        self.progressive_list(transactions.len(), &|merkle, index| {
            merkle.progressive_byte_list(transactions.get(index).unwrap_or_default())
        })
    }

    fn execution_payload(&mut self, payload: &ExecutionPayload<'_>, fork: PayloadFork) -> B256 {
        let extra_data = {
            let chunks = payload.extra_data.len().div_ceil(32);
            let limit = depth_for(MAX_EXTRA_DATA_BYTES.div_ceil(32));
            let root = self.byte_subtree(payload.extra_data, 0, chunks, limit);
            self.hash(&root, &length_chunk(payload.extra_data.len()))
        };
        let mut fields: [B256; EXECUTION_PAYLOAD_FIELDS] = [
            payload.parent_hash,
            chunk(&payload.fee_recipient.0, 0),
            payload.state_root,
            payload.receipts_root,
            self.byte_vector(payload.logs_bloom),
            payload.prev_randao,
            uint64(payload.block_number),
            uint64(payload.gas_limit),
            uint64(payload.gas_used),
            uint64(payload.timestamp),
            extra_data,
            uint256(&payload.base_fee_per_gas.0),
            payload.block_hash,
            self.transactions(&payload.transactions),
            self.fixed_list(&payload.withdrawals, &WITHDRAWAL_FIELDS),
            uint64(payload.blob_gas_used),
            uint64(payload.excess_blob_gas),
            B256::ZERO,
            B256::ZERO,
        ];
        let active = match fork {
            PayloadFork::Gloas => {
                let [.., block_access_list, slot_number] = &mut fields;
                *block_access_list = self.progressive_byte_list(payload.block_access_list);
                *slot_number = uint64(payload.slot_number);
                EXECUTION_PAYLOAD_FIELDS
            }
            PayloadFork::ElectraFulu => EXECUTION_PAYLOAD_V3_FIELDS,
        };
        self.progressive_container(fields.get(..active).unwrap_or(&fields))
    }

    fn execution_requests(&mut self, requests: &ExecutionRequests<'_>, fork: PayloadFork) -> B256 {
        let mut fields: [B256; EXECUTION_REQUESTS_FIELDS] = [
            self.fixed_list(&requests.deposits, &DEPOSIT_REQUEST_FIELDS),
            self.fixed_list(&requests.withdrawals, &WITHDRAWAL_REQUEST_FIELDS),
            self.fixed_list(&requests.consolidations, &CONSOLIDATION_REQUEST_FIELDS),
            B256::ZERO,
            B256::ZERO,
        ];
        let active = match fork {
            PayloadFork::Gloas => {
                let [.., builder_deposits, builder_exits] = &mut fields;
                *builder_deposits =
                    self.fixed_list(&requests.builder_deposits, &BUILDER_DEPOSIT_REQUEST_FIELDS);
                *builder_exits =
                    self.fixed_list(&requests.builder_exits, &BUILDER_EXIT_REQUEST_FIELDS);
                EXECUTION_REQUESTS_FIELDS
            }
            PayloadFork::ElectraFulu => EXECUTION_REQUESTS_ELECTRA_FULU_FIELDS,
        };
        self.progressive_container(fields.get(..active).unwrap_or(&fields))
    }
}

/// Leaves in a subtree of depth `depth`, saturated where `2^depth` exceeds `usize`.
fn width(depth: usize) -> usize {
    u32::try_from(depth)
        .ok()
        .and_then(|shift| 1usize.checked_shl(shift))
        .unwrap_or(usize::MAX)
}

/// The depth of the smallest tree with at least `count` leaves.
fn depth_for(count: usize) -> usize {
    count
        .checked_next_power_of_two()
        .map_or(usize::BITS, usize::trailing_zeros) as usize
}

/// Chunk `index` of `bytes`, zero-padded past the end.
fn chunk(bytes: &[u8], index: usize) -> B256 {
    let rest = index
        .checked_mul(32)
        .and_then(|start| bytes.get(start..))
        .unwrap_or_default();
    if let Some(full) = rest.first_chunk::<32>() {
        return B256(*full);
    }
    let mut padded = [0u8; 32];
    for (byte, value) in padded.iter_mut().zip(rest) {
        *byte = *value;
    }
    B256(padded)
}

fn node_of(hash: &B256) -> Node {
    let mut node = [0u64; 4];
    for (word, bytes) in node.iter_mut().zip(hash.0.as_chunks::<8>().0) {
        *word = u64::from_le_bytes(*bytes);
    }
    node
}

fn hash_of(node: &Node) -> B256 {
    let mut hash = B256::ZERO;
    for (bytes, word) in hash.0.as_chunks_mut::<8>().0.iter_mut().zip(node) {
        *bytes = word.to_le_bytes();
    }
    hash
}

fn leaf_at(leaves: &[B256], index: usize) -> B256 {
    leaves.get(index).copied().unwrap_or_default()
}

fn uint64(value: u64) -> B256 {
    chunk(&value.to_le_bytes(), 0)
}

fn uint256(limbs: &[u64; 4]) -> B256 {
    let mut bytes = [0u8; 32];
    let (words, _) = bytes.as_chunks_mut::<8>();
    for (word, limb) in words.iter_mut().zip(limbs) {
        *word = limb.to_le_bytes();
    }
    B256(bytes)
}

fn length_chunk(length: usize) -> B256 {
    uint64(length as u64)
}

/// The `Bitvector[256]` of a progressive container whose first `count` fields are all
/// active, packed least significant bit first.
fn active_fields(count: usize) -> B256 {
    let mut bits = [0u8; 32];
    for (index, byte) in bits.iter_mut().enumerate() {
        let set = count.saturating_sub(index.saturating_mul(8)).min(8);
        *byte = u8::MAX.checked_shr(8 - set as u32).unwrap_or(0);
    }
    B256(bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;

    fn sha(left: &B256, right: &B256) -> B256 {
        let mut data = [0u8; 64];
        data[..32].copy_from_slice(&left.0);
        data[32..].copy_from_slice(&right.0);
        HostCrypto.sha256(&data)
    }

    fn filled(byte: u8) -> B256 {
        B256([byte; 32])
    }

    /// A plain recursive merkleization of a subtree, written for clarity rather than speed:
    /// the oracle of the tests below.
    fn subtree_reference<F>(
        merkle: &mut Merkleizer<'_, HostCrypto>,
        first: usize,
        count: usize,
        depth: usize,
        leaf: &F,
    ) -> B256
    where
        F: Fn(&mut Merkleizer<'_, HostCrypto>, usize) -> B256,
    {
        if count == 0 {
            return merkle.zero(depth);
        }
        let Some(below) = depth.checked_sub(1) else {
            return leaf(merkle, first);
        };
        let half = width(below);
        let left_count = count.min(half);
        let left = subtree_reference(merkle, first, left_count, below, leaf);
        let right = subtree_reference(
            merkle,
            first.saturating_add(half),
            count - left_count,
            below,
            leaf,
        );
        sha(&left, &right)
    }

    /// The progressive merkleization over [`subtree_reference`].
    fn progressive_reference<F>(
        merkle: &mut Merkleizer<'_, HostCrypto>,
        first: usize,
        remaining: usize,
        depth: usize,
        leaf: &F,
    ) -> B256
    where
        F: Fn(&mut Merkleizer<'_, HostCrypto>, usize) -> B256,
    {
        if remaining == 0 {
            return B256::ZERO;
        }
        let here = remaining.min(width(depth));
        let left = subtree_reference(merkle, first, here, depth, leaf);
        let right = progressive_reference(merkle, first + here, remaining - here, depth + 2, leaf);
        sha(&left, &right)
    }

    /// Distinct leaves, none a zero chunk.
    fn leaves(count: usize) -> Vec<B256> {
        (0..count)
            .map(|index| {
                let mut leaf = [0u8; 32];
                leaf[..8].copy_from_slice(&(index as u64 * 0x9e37_79b9 + 1).to_le_bytes());
                leaf[31] = 0xa5;
                B256(leaf)
            })
            .collect()
    }

    #[test]
    fn the_frontier_matches_the_recursive_merkleization() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let all = leaves(80);
        for count in 0..=70 {
            let least = depth_for(count);
            for depth in least..=least + 3 {
                for first in [0, 1, 5] {
                    let leaf =
                        |_: &mut Merkleizer<'_, HostCrypto>, index: usize| leaf_at(&all, index);
                    let expected = subtree_reference(&mut merkle, first, count, depth, &leaf);
                    let got = merkle.subtree(first, count, depth, &leaf);
                    assert_eq!(
                        got, expected,
                        "{count} leaves from {first} at depth {depth}"
                    );
                }
            }
        }
    }

    /// `2^k - 1` leaves leave a node pending at each level below k, the most a frontier of that
    /// many leaves holds; the zero padding then joins them up to the depth, at most 64.
    #[test]
    fn a_frontier_pending_at_every_level_matches_the_recursive_merkleization() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let leaf = |_: &mut Merkleizer<'_, HostCrypto>, index: usize| {
            let mut leaf = [0u8; 32];
            leaf[..8].copy_from_slice(&(index as u64 * 0x9e37_79b9 + 1).to_le_bytes());
            B256(leaf)
        };
        for k in [1, 2, 7, 12, 15] {
            let count = (1 << k) - 1;
            for depth in [k, k + 1, 40, 64] {
                let expected = subtree_reference(&mut merkle, 3, count, depth, &leaf);
                let got = merkle.subtree(3, count, depth, &leaf);
                assert_eq!(got, expected, "{count} leaves at depth {depth}");
            }
        }
    }

    /// Every byte length around the 32- and 64-byte boundaries, from the chunk offsets the
    /// progressive levels start at, hashed two chunks at a time from the bytes.
    #[test]
    fn byte_subtrees_match_the_recursive_merkleization() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let bytes: Vec<u8> = (0..700u32).map(|index| (index * 37 + 11) as u8).collect();
        for len in 0..=700 {
            let data = &bytes[..len];
            let chunks = len.div_ceil(32);
            for first in [0, 1, 5, 21] {
                let count = chunks.saturating_sub(first);
                let least = depth_for(count);
                for depth in [least, least + 1, least + 3] {
                    let leaf =
                        |_: &mut Merkleizer<'_, HostCrypto>, index: usize| chunk(data, index);
                    let expected = subtree_reference(&mut merkle, first, count, depth, &leaf);
                    let got = merkle.byte_subtree(data, first, count, depth);
                    assert_eq!(
                        got, expected,
                        "{len} bytes from chunk {first} at depth {depth}"
                    );
                }
            }
            let leaf = |_: &mut Merkleizer<'_, HostCrypto>, index: usize| chunk(data, index);
            let root = progressive_reference(&mut merkle, 0, chunks, 0, &leaf);
            let expected = sha(&root, &length_chunk(len));
            assert_eq!(merkle.progressive_byte_list(data), expected, "{len} bytes");
        }
    }

    /// Byte lists long enough for levels past [`FLAT_DEPTH`], whose subtrees are hashed 16 chunks
    /// at a time: lengths one byte around every 512-byte group up to 12,800 bytes, and every
    /// length around the level boundaries at 85 and 341 chunks.
    #[test]
    fn deep_byte_subtrees_match_the_recursive_merkleization() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let bytes: Vec<u8> = (0..12_900u32).map(|index| (index * 53 + 7) as u8).collect();
        let mut lengths: Vec<usize> = (1..=25)
            .flat_map(|group| {
                let edge = 512 * group;
                [edge - 33, edge - 1, edge, edge + 1, edge + 31]
            })
            .collect();
        lengths.extend((85 * 32 - 40..85 * 32 + 40).chain(341 * 32 - 40..341 * 32 + 40));
        for len in lengths {
            let data = &bytes[..len];
            let chunks = len.div_ceil(32);
            let leaf = |_: &mut Merkleizer<'_, HostCrypto>, index: usize| chunk(data, index);
            for (first, depth) in [(0, depth_for(chunks)), (5, 6), (21, 6), (85, 8)] {
                let count = chunks.saturating_sub(first).min(width(depth));
                let expected = subtree_reference(&mut merkle, first, count, depth, &leaf);
                let got = merkle.byte_subtree(data, first, count, depth);
                assert_eq!(
                    got, expected,
                    "{len} bytes from chunk {first} at depth {depth}"
                );
            }
            let root = progressive_reference(&mut merkle, 0, chunks, 0, &leaf);
            let expected = sha(&root, &length_chunk(len));
            assert_eq!(merkle.progressive_byte_list(data), expected, "{len} bytes");
        }
    }

    /// `List[Bytes32, 4096]`: the hashes in a tree of 4,096 leaves, the count mixed in.
    #[test]
    fn a_list_is_merkleized_at_its_limits_depth() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let all = leaves(4096);
        for count in [0, 1, 2, 3, 5, 64, 4095, 4096] {
            let leaf = |_: &mut Merkleizer<'_, HostCrypto>, index: usize| leaf_at(&all, index);
            let root = subtree_reference(&mut merkle, 0, count, 12, &leaf);
            let expected = sha(&root, &length_chunk(count));
            assert_eq!(merkle.list(count, 4096, &leaf), expected, "{count} hashes");
        }
        // One hash: the hash beside the zero subtrees of levels 0 to 11.
        let mut root = filled(7);
        for level in 0..12 {
            root = sha(&root, &merkle.zero(level));
        }
        let one = merkle.list(1, 4096, &|_, _| filled(7));
        assert_eq!(one, sha(&root, &length_chunk(1)));
    }

    #[test]
    fn zero_hashes_double_each_level() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        assert_eq!(merkle.zero(0), B256::ZERO);
        let one = sha(&B256::ZERO, &B256::ZERO);
        assert_eq!(merkle.zero(1), one);
        assert_eq!(merkle.zero(2), sha(&one, &one));
        // The well-known depth-1 zero hash.
        assert_eq!(
            primitives::hex::encode(&one.0),
            "f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b"
        );
        let mut deep = merkle.zero(ZERO_HASHES - 1);
        deep = sha(&deep, &deep);
        assert_eq!(merkle.zero(ZERO_HASHES), deep);
    }

    #[test]
    fn subtree_pads_with_zero_subtrees() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let leaves = [filled(1), filled(2), filled(3)];
        let root = merkle.subtree(0, 3, 2, &|_, index| leaf_at(&leaves, index));
        let expected = sha(&sha(&filled(1), &filled(2)), &sha(&filled(3), &B256::ZERO));
        assert_eq!(root, expected);
        let lone = merkle.subtree(0, 1, 2, &|_, index| leaf_at(&leaves, index));
        let zero_1 = sha(&B256::ZERO, &B256::ZERO);
        assert_eq!(lone, sha(&sha(&filled(1), &B256::ZERO), &zero_1));
    }

    #[test]
    fn progressive_fills_levels_of_one_four_sixteen() {
        let mut merkle = Merkleizer::new(&HostCrypto);
        let leaves: Vec<B256> = (1..=6).map(filled).collect();
        let root = merkle.progressive(leaves.len(), &|_, index| leaf_at(&leaves, index));
        let level_1 = sha(&sha(&filled(2), &filled(3)), &sha(&filled(4), &filled(5)));
        let mut level_2 = sha(&filled(6), &B256::ZERO);
        let mut zero = sha(&B256::ZERO, &B256::ZERO);
        for _ in 1..4 {
            level_2 = sha(&level_2, &zero);
            zero = sha(&zero, &zero);
        }
        let expected = sha(&filled(1), &sha(&level_1, &sha(&level_2, &B256::ZERO)));
        assert_eq!(root, expected);
        assert_eq!(merkle.progressive(0, &|_, _| filled(9)), B256::ZERO);
        assert_eq!(
            merkle.progressive(1, &|_, _| filled(9)),
            sha(&filled(9), &B256::ZERO)
        );
    }

    #[test]
    fn active_fields_set_one_bit_per_field() {
        // remerkleable packs active fields LSB first: 19 fields are ff ff 07, 5 fields are 1f.
        let mut nineteen = [0u8; 32];
        nineteen[..3].copy_from_slice(&[0xff, 0xff, 0x07]);
        assert_eq!(active_fields(19), B256(nineteen));
        let mut five = [0u8; 32];
        five[0] = 0x1f;
        assert_eq!(active_fields(5), B256(five));
        assert_eq!(active_fields(256), B256([0xff; 32]));
        assert_eq!(active_fields(0), B256::ZERO);
    }

    #[test]
    fn chunks_pad_and_split_bytes() {
        let bytes: Vec<u8> = (0..40).collect();
        let mut second = [0u8; 32];
        second[..8].copy_from_slice(&bytes[32..]);
        assert_eq!(chunk(&bytes, 0).0[..], bytes[..32]);
        assert_eq!(chunk(&bytes, 1), B256(second));
        assert_eq!(chunk(&bytes, 2), B256::ZERO);
        assert_eq!(chunk(&bytes, usize::MAX), B256::ZERO);
        assert_eq!(depth_for(0), 0);
        assert_eq!(depth_for(1), 0);
        assert_eq!(depth_for(5), 3);
        assert_eq!(depth_for(8), 3);
        assert_eq!(width(64), usize::MAX);
    }

    #[test]
    fn uint256_chunk_is_little_endian() {
        let chunk = uint256(&[1, 0, 0, 1 << 63]);
        assert_eq!(chunk.0[0], 1);
        assert_eq!(chunk.0[31], 0x80);
        assert_eq!(uint64(0x0102).0[..2], [0x02, 0x01]);
    }
}
