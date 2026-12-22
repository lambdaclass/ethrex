//! Native historical Merkle commitments and lazy subtree reconstruction for inline-Merkle
//! (`EthrexDB` v6) sparse archives.
//!
//! Instead of maintaining a legacy parallel trie or duplicating per-block trie diffs, a native
//! sparse archive stores:
//! - compact, physical-independent depth-3 (`4,096`-bucket) state commitments at stride
//!   checkpoints (`MERKLE_CHECKPOINTS` + `MERKLE_STATE_HISTORY`),
//! - compact per-block depth-1 root commitments (`MERKLE_BLOCK_ROOT`) so single-account proof
//!   reads only touch 1 of 16 first-nibble shards, and
//! - compact per-block depth-3 dirty-bucket sets (`MERKLE_DIRTY_PREFIXES`) so historical reads
//!   know in O(1) which buckets changed between a target block and its nearest checkpoint.
//!
//! At read time, historical subtrees are lazily reconstructed by merge-joining ordered prefix
//! scans from the pinned live snapshot with Archive RocksDB's flat reverse-diff history, and
//! every reconstructed shard, bucket, and storage trie is cryptographically verified against the
//! target block's committed `state_root` / `storage_root` (failing closed on any mismatch).

use std::{
    cmp::Ordering,
    collections::VecDeque,
    hash::Hash,
    sync::{
        Arc, Condvar, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
};

use ethrex_common::{
    H256,
    constants::EMPTY_TRIE_HASH,
    seeded_hash::SeededHashMap,
    types::{AccountState, BlockNumber},
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    api::{NativeMptChildRef, NativeSubtreeSummary},
    error::StoreError,
};
use ethrex_trie::{
    Nibbles, Node, NodeHash, NodeRef, TrieDB, TrieError,
    node::{BranchNode, ExtensionNode, LeafNode},
};
use rocksdb::ReadOptions;

use crate::{
    index::HistoryCf,
    keys::{HistorySchema, decode_history_key, decode_history_value_for},
    lookup::HistoryReader,
    snapshot::ArchiveSnapshot,
    store::history_cf_name,
};

/// Checkpoint manifest column family (`checkpoint_be64` -> [`MerkleCheckpointManifest`]).
pub const MERKLE_CHECKPOINTS: &str = "merkle_checkpoints";
/// Sharded depth-3 state commitments (`checkpoint_be64 || shard_u8` -> 256 [`HistoricalSubtree`]s).
pub const MERKLE_STATE_HISTORY: &str = "merkle_state_history";
/// Per-block root commitment (`block_be64` -> [`HistoricalRootSummary`]).
pub const MERKLE_BLOCK_ROOT: &str = "merkle_block_root";
/// Per-block depth-3 dirty bucket sets (`block_be64` -> [`DirtyBucketSet`]).
pub const MERKLE_DIRTY_PREFIXES: &str = "merkle_dirty_prefixes";
/// Reserved for adaptive large-contract storage checkpoint commitments.
pub const MERKLE_STORAGE_HISTORY: &str = "merkle_storage_history";

/// All column families owned by the native historical Merkle commitment subsystem.
pub const NATIVE_MERKLE_CFS: [&str; 5] = [
    MERKLE_CHECKPOINTS,
    MERKLE_STATE_HISTORY,
    MERKLE_BLOCK_ROOT,
    MERKLE_DIRTY_PREFIXES,
    MERKLE_STORAGE_HISTORY,
];

/// State anchor depth stored at native checkpoints (`16^3 = 4,096` buckets, 16 shards of 256).
pub const NATIVE_ANCHOR_DEPTH: usize = 3;
/// Total depth-3 buckets (`16^3`).
pub const NATIVE_LEVEL3_BUCKETS: usize = 4096;
/// Number of first-nibble shards (`0x0..=0xf`).
pub const NATIVE_STATE_SHARDS: usize = 16;
/// Depth-3 buckets per first-nibble shard (`16^2`).
pub const NATIVE_BUCKETS_PER_SHARD: usize = 256;

const CHECKPOINT_MANIFEST_VERSION: u8 = 1;

/// Physical-independent Ethereum Yellow Paper MPT child reference.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HistoricalChildRef {
    #[default]
    Empty,
    Hash(H256),
    Inline(Vec<u8>),
}

impl HistoricalChildRef {
    pub fn from_rlp(rlp: &[u8]) -> Self {
        if rlp.len() < 32 {
            Self::Inline(rlp.to_vec())
        } else {
            Self::Hash(keccak(rlp))
        }
    }

    pub fn to_node_ref(&self) -> NodeRef {
        match self {
            Self::Empty => NodeRef::default(),
            Self::Hash(h) => NodeRef::Hash(NodeHash::Hashed(*h)),
            Self::Inline(bytes) => {
                // `NodeHash::Inline` accepts up to 31 bytes (RLP < 32 bytes).
                NodeRef::Hash(NodeHash::from_encoded(bytes, &NativeCrypto))
            }
        }
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Empty => out.push(0),
            Self::Hash(h) => {
                out.push(1);
                out.extend_from_slice(h.as_bytes());
            }
            Self::Inline(bytes) => {
                debug_assert!(bytes.len() < 32);
                out.push(2);
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
        }
    }

    fn decode_from(input: &mut &[u8]) -> Result<Self, StoreError> {
        let tag = read_u8(input, "HistoricalChildRef tag")?;
        match tag {
            0 => Ok(Self::Empty),
            1 => Ok(Self::Hash(read_h256(input, "HistoricalChildRef hash")?)),
            2 => {
                let len = usize::from(read_u8(input, "HistoricalChildRef inline len")?);
                if len >= 32 {
                    return Err(StoreError::Custom(format!(
                        "malformed HistoricalChildRef inline length {len}"
                    )));
                }
                let bytes = read_bytes(input, len, "HistoricalChildRef inline bytes")?;
                Ok(Self::Inline(bytes.to_vec()))
            }
            other => Err(StoreError::Custom(format!(
                "unknown HistoricalChildRef tag {other}"
            ))),
        }
    }
}

impl From<&NativeMptChildRef> for HistoricalChildRef {
    fn from(r: &NativeMptChildRef) -> Self {
        match r {
            NativeMptChildRef::Empty => Self::Empty,
            NativeMptChildRef::Hash(h) => Self::Hash(*h),
            NativeMptChildRef::Inline(b) => Self::Inline(b.clone()),
        }
    }
}

/// Canonical, physical-independent subtree commitment for all keys sharing a nibble prefix.
///
/// Singletons store only the 32-byte hashed key (never a depth-dependent precomputed leaf hash),
/// so branch collapses and extensions always recompute the exact Yellow Paper leaf encoding at
/// the target depth from historical flat state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HistoricalSubtree {
    #[default]
    Empty,
    Singleton {
        key: H256,
    },
    Branch {
        /// Exact root-relative nibble path (`0..=64` nibbles, each `0..=15`) of the topmost
        /// Ethereum MPT Branch node under this prefix.
        branch_path: Vec<u8>,
        branch_ref: HistoricalChildRef,
    },
}

impl HistoricalSubtree {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Empty => out.push(0),
            Self::Singleton { key } => {
                out.push(1);
                out.extend_from_slice(key.as_bytes());
            }
            Self::Branch {
                branch_path,
                branch_ref,
            } => {
                out.push(2);
                encode_packed_nibbles(branch_path, out);
                branch_ref.encode_into(out);
            }
        }
    }

    pub fn decode_from(input: &mut &[u8]) -> Result<Self, StoreError> {
        let tag = read_u8(input, "HistoricalSubtree tag")?;
        match tag {
            0 => Ok(Self::Empty),
            1 => Ok(Self::Singleton {
                key: read_h256(input, "HistoricalSubtree singleton key")?,
            }),
            2 => {
                let branch_path = decode_packed_nibbles(input)?;
                let branch_ref = HistoricalChildRef::decode_from(input)?;
                Ok(Self::Branch {
                    branch_path,
                    branch_ref,
                })
            }
            other => Err(StoreError::Custom(format!(
                "unknown HistoricalSubtree tag {other}"
            ))),
        }
    }
}

impl From<&NativeSubtreeSummary> for HistoricalSubtree {
    fn from(s: &NativeSubtreeSummary) -> Self {
        match s {
            NativeSubtreeSummary::Empty => Self::Empty,
            NativeSubtreeSummary::SingleLeaf { key, .. }
            | NativeSubtreeSummary::HashedSingleLeaf { key, .. } => Self::Singleton { key: *key },
            NativeSubtreeSummary::BranchAt {
                branch_path,
                branch_ref,
                ..
            } => Self::Branch {
                branch_path: branch_path.clone(),
                branch_ref: HistoricalChildRef::from(branch_ref),
            },
        }
    }
}

/// Atomic completeness manifest for one native Merkle checkpoint in [`MERKLE_CHECKPOINTS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleCheckpointManifest {
    pub block_number: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
    pub anchor_depth: u8,
}

impl MerkleCheckpointManifest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 8 + 32 + 32 + 1);
        out.push(CHECKPOINT_MANIFEST_VERSION);
        out.extend_from_slice(&self.block_number.to_be_bytes());
        out.extend_from_slice(self.block_hash.as_bytes());
        out.extend_from_slice(self.state_root.as_bytes());
        out.push(self.anchor_depth);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let mut cursor = bytes;
        let version = read_u8(&mut cursor, "MerkleCheckpointManifest version")?;
        if version != CHECKPOINT_MANIFEST_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported MerkleCheckpointManifest version {version}"
            )));
        }
        let block_number = u64::from_be_bytes(
            read_bytes(&mut cursor, 8, "MerkleCheckpointManifest block_number")?
                .try_into()
                .expect("8 bytes"),
        );
        let block_hash = read_h256(&mut cursor, "MerkleCheckpointManifest block_hash")?;
        let state_root = read_h256(&mut cursor, "MerkleCheckpointManifest state_root")?;
        let anchor_depth = read_u8(&mut cursor, "MerkleCheckpointManifest anchor_depth")?;
        if !cursor.is_empty() {
            return Err(StoreError::Custom(
                "trailing bytes in MerkleCheckpointManifest".to_string(),
            ));
        }
        Ok(Self {
            block_number,
            block_hash,
            state_root,
            anchor_depth,
        })
    }
}

/// Per-block root commitment stored in [`MERKLE_BLOCK_ROOT`].
///
/// Storing the 16 depth-1 child commitments lets single-account proofs avoid reading or
/// reconstructing the other 15 first-nibble shards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoricalRootSummary {
    Empty,
    Single(HistoricalSubtree),
    Branch16(Box<[HistoricalSubtree; 16]>),
    SameAsParent,
}

impl HistoricalRootSummary {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        match self {
            Self::Empty => out.push(0),
            Self::Single(sub) => {
                out.push(1);
                sub.encode_into(&mut out);
            }
            Self::Branch16(children) => {
                out.push(2);
                for child in children.iter() {
                    child.encode_into(&mut out);
                }
            }
            Self::SameAsParent => out.push(3),
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let mut cursor = bytes;
        let tag = read_u8(&mut cursor, "HistoricalRootSummary tag")?;
        let res = match tag {
            0 => Self::Empty,
            1 => Self::Single(HistoricalSubtree::decode_from(&mut cursor)?),
            2 => {
                let mut children: [HistoricalSubtree; 16] =
                    std::array::from_fn(|_| HistoricalSubtree::Empty);
                for child in &mut children {
                    *child = HistoricalSubtree::decode_from(&mut cursor)?;
                }
                Self::Branch16(Box::new(children))
            }
            3 => Self::SameAsParent,
            other => {
                return Err(StoreError::Custom(format!(
                    "unknown HistoricalRootSummary tag {other}"
                )));
            }
        };
        if !cursor.is_empty() {
            return Err(StoreError::Custom(
                "trailing bytes in HistoricalRootSummary".to_string(),
            ));
        }
        Ok(res)
    }
}

/// Compact set of depth-3 state buckets (`0..4096`) modified in a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyBucketSet {
    /// Sorted unique bucket indices (`<= 255` buckets).
    Sparse(Vec<u16>),
    /// Raw 4,096-bit little-endian bitmap (`512` bytes).
    Dense(Box<[u8; 512]>),
}

impl DirtyBucketSet {
    pub fn from_buckets(mut buckets: Vec<u16>) -> Self {
        buckets.retain(|&b| usize::from(b) < NATIVE_LEVEL3_BUCKETS);
        buckets.sort_unstable();
        buckets.dedup();
        if buckets.len() <= 255 {
            Self::Sparse(buckets)
        } else {
            let mut bits = Box::new([0u8; 512]);
            for b in buckets {
                bits[usize::from(b >> 3)] |= 1u8 << (b & 7);
            }
            Self::Dense(bits)
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Sparse(buckets) => {
                let mut out = Vec::with_capacity(2 + buckets.len() * 2);
                out.push(0);
                out.push(buckets.len() as u8);
                for &b in buckets {
                    out.extend_from_slice(&b.to_be_bytes());
                }
                out
            }
            Self::Dense(bits) => {
                let mut out = Vec::with_capacity(1 + 512);
                out.push(1);
                out.extend_from_slice(bits.as_slice());
                out
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let mut cursor = bytes;
        let tag = read_u8(&mut cursor, "DirtyBucketSet tag")?;
        let res = match tag {
            0 => {
                let len = usize::from(read_u8(&mut cursor, "DirtyBucketSet sparse len")?);
                let mut buckets = Vec::with_capacity(len);
                for _ in 0..len {
                    let b = u16::from_be_bytes(
                        read_bytes(&mut cursor, 2, "DirtyBucketSet bucket")?
                            .try_into()
                            .expect("2 bytes"),
                    );
                    if usize::from(b) >= NATIVE_LEVEL3_BUCKETS {
                        return Err(StoreError::Custom(format!(
                            "DirtyBucketSet bucket {b} out of range"
                        )));
                    }
                    buckets.push(b);
                }
                Self::Sparse(buckets)
            }
            1 => {
                let raw = read_bytes(&mut cursor, 512, "DirtyBucketSet dense bitmap")?;
                let mut bits = Box::new([0u8; 512]);
                bits.copy_from_slice(raw);
                Self::Dense(bits)
            }
            other => {
                return Err(StoreError::Custom(format!(
                    "unknown DirtyBucketSet tag {other}"
                )));
            }
        };
        if !cursor.is_empty() {
            return Err(StoreError::Custom(
                "trailing bytes in DirtyBucketSet".to_string(),
            ));
        }
        Ok(res)
    }

    /// Marks every dirty bucket from `self` into a 4,096-bit `[u64; 64]` accumulator.
    pub fn merge_into(&self, acc: &mut [u64; 64]) {
        match self {
            Self::Sparse(buckets) => {
                for &b in buckets {
                    let idx = usize::from(b);
                    acc[idx >> 6] |= 1u64 << (idx & 63);
                }
            }
            Self::Dense(bits) => {
                for (word_idx, chunk) in bits.as_chunks::<8>().0.iter().enumerate() {
                    acc[word_idx] |= u64::from_le_bytes(*chunk);
                }
            }
        }
    }
}

/// Complete native Merkle data staged for one block or checkpoint commit into Archive RocksDB.
#[derive(Debug, Clone, Default)]
pub struct NativeMerkleBlockData {
    pub block_number: BlockNumber,
    /// Optional per-block depth-1 root summary (`MERKLE_BLOCK_ROOT`).
    pub root_summary: Option<HistoricalRootSummary>,
    /// Depth-3 buckets dirtied by this block (`MERKLE_DIRTY_PREFIXES`).
    pub dirty_buckets: Option<DirtyBucketSet>,
    /// Optional full depth-3 checkpoint payload (`MERKLE_CHECKPOINTS` + `MERKLE_STATE_HISTORY`).
    pub checkpoint: Option<(MerkleCheckpointManifest, Vec<HistoricalSubtree>)>,
}

/// Key in [`MERKLE_STATE_HISTORY`] for `(checkpoint, shard)` (`shard in 0..16`).
pub fn state_shard_key(checkpoint: BlockNumber, shard: u8) -> [u8; 9] {
    let mut key = [0u8; 9];
    key[..8].copy_from_slice(&checkpoint.to_be_bytes());
    key[8] = shard;
    key
}

/// Encodes one 256-bucket first-nibble shard of depth-3 commitments.
pub fn encode_state_shard(buckets: &[HistoricalSubtree]) -> Result<Vec<u8>, StoreError> {
    if buckets.len() != NATIVE_BUCKETS_PER_SHARD {
        return Err(StoreError::Custom(format!(
            "expected {NATIVE_BUCKETS_PER_SHARD} buckets in state shard, got {}",
            buckets.len()
        )));
    }
    let mut out = Vec::with_capacity(buckets.len() * 36);
    for b in buckets {
        b.encode_into(&mut out);
    }
    Ok(out)
}

/// Decodes one 256-bucket first-nibble shard of depth-3 commitments.
pub fn decode_state_shard(bytes: &[u8]) -> Result<Vec<HistoricalSubtree>, StoreError> {
    let mut cursor = bytes;
    let mut out = Vec::with_capacity(NATIVE_BUCKETS_PER_SHARD);
    for _ in 0..NATIVE_BUCKETS_PER_SHARD {
        out.push(HistoricalSubtree::decode_from(&mut cursor)?);
    }
    if !cursor.is_empty() {
        return Err(StoreError::Custom(
            "trailing bytes in MERKLE_STATE_HISTORY shard".to_string(),
        ));
    }
    Ok(out)
}

// ============================================================================
// Pure nibble & Yellow Paper MPT building / combination engine
// ============================================================================

#[inline]
pub fn nibble_at(hash: &H256, idx: usize) -> u8 {
    let b = hash.0[idx >> 1];
    if (idx & 1) == 0 { b >> 4 } else { b & 0x0f }
}

#[inline]
pub fn bucket_index_3(hash: &H256) -> usize {
    (usize::from(hash.0[0]) << 4) | usize::from(hash.0[1] >> 4)
}

#[inline]
pub fn prefix_3_nibbles(bucket_idx: usize) -> [u8; 3] {
    [
        ((bucket_idx >> 8) & 0x0f) as u8,
        ((bucket_idx >> 4) & 0x0f) as u8,
        (bucket_idx & 0x0f) as u8,
    ]
}

fn h256_to_nibbles(hash: &H256) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &b) in hash.0.iter().enumerate() {
        out[i * 2] = b >> 4;
        out[i * 2 + 1] = b & 0x0f;
    }
    out
}

fn common_nibble_prefix_len(a: &H256, b: &H256, start_depth: usize) -> usize {
    let mut d = start_depth;
    while d < 64 && nibble_at(a, d) == nibble_at(b, d) {
        d += 1;
    }
    d
}

fn encode_leaf_rlp(remaining_nibbles: &[u8], value_rlp: &[u8]) -> Vec<u8> {
    let mut path = Nibbles::from_hex(remaining_nibbles.to_vec());
    path.append(16);
    Node::Leaf(LeafNode::new(path, value_rlp.to_vec())).encode_to_vec()
}

fn encode_extension_rlp(shared_nibbles: &[u8], child: &HistoricalChildRef) -> Vec<u8> {
    let ext = ExtensionNode::new(
        Nibbles::from_hex(shared_nibbles.to_vec()),
        child.to_node_ref(),
    );
    Node::Extension(ext).encode_to_vec()
}

fn encode_branch_rlp(children: &[HistoricalChildRef; 16]) -> Vec<u8> {
    let choices: [NodeRef; 16] = std::array::from_fn(|i| children[i].to_node_ref());
    Node::Branch(Box::new(BranchNode::new(choices))).encode_to_vec()
}

/// Builds the exact canonical Yellow Paper MPT subtree for strictly sorted, unique `(H256, rlp)`
/// entries all sharing `bucket_prefix` (`0..=64` nibbles).
///
/// Emits every non-inline (`>= 32 B`) MPT node under the topmost branch into `out_nodes` keyed by
/// its exact root-relative `Nibbles` path, and returns the exact [`HistoricalSubtree`] summary.
pub fn build_bucket_mpt(
    bucket_prefix: &[u8],
    entries: &[(H256, Vec<u8>)],
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> HistoricalSubtree {
    build_bucket_mpt_opt(bucket_prefix, entries, Some(out_nodes))
}

/// Computes the exact [`HistoricalSubtree`] commitment for strictly sorted, unique `(H256, rlp)`
/// entries sharing `bucket_prefix` without materializing any intermediate MPT node map.
pub fn build_bucket_mpt_summary_only(
    bucket_prefix: &[u8],
    entries: &[(H256, Vec<u8>)],
) -> HistoricalSubtree {
    build_bucket_mpt_opt(bucket_prefix, entries, None)
}

fn build_bucket_mpt_opt(
    bucket_prefix: &[u8],
    entries: &[(H256, Vec<u8>)],
    out_nodes: Option<&mut Vec<(Nibbles, Vec<u8>)>>,
) -> HistoricalSubtree {
    match entries {
        [] => HistoricalSubtree::Empty,
        [(key, _)] => HistoricalSubtree::Singleton { key: *key },
        many => {
            let start_depth = bucket_prefix.len();
            let first_key = &many[0].0;
            let last_key = &many[many.len() - 1].0;
            let branch_depth = common_nibble_prefix_len(first_key, last_key, start_depth);
            let branch_path: Vec<u8> = (0..branch_depth).map(|i| nibble_at(first_key, i)).collect();
            let branch_ref = build_branch_at_depth(many, branch_depth, &branch_path, out_nodes);
            HistoricalSubtree::Branch {
                branch_path,
                branch_ref,
            }
        }
    }
}

fn build_branch_at_depth(
    entries: &[(H256, Vec<u8>)],
    depth: usize,
    branch_path: &[u8],
    mut out_nodes: Option<&mut Vec<(Nibbles, Vec<u8>)>>,
) -> HistoricalChildRef {
    debug_assert!(entries.len() >= 2 && depth < 64);
    let mut children: [HistoricalChildRef; 16] = std::array::from_fn(|_| HistoricalChildRef::Empty);
    let mut cursor = 0usize;
    while cursor < entries.len() {
        let nib = nibble_at(&entries[cursor].0, depth);
        let start = cursor;
        cursor += 1;
        while cursor < entries.len() && nibble_at(&entries[cursor].0, depth) == nib {
            cursor += 1;
        }
        let group = &entries[start..cursor];

        if group.len() == 1 {
            let (key, val) = &group[0];
            let all_nibs = h256_to_nibbles(key);
            let leaf_rlp = encode_leaf_rlp(&all_nibs[depth + 1..], val);
            let cref = HistoricalChildRef::from_rlp(&leaf_rlp);
            if matches!(cref, HistoricalChildRef::Hash(_))
                && let Some(nodes) = out_nodes.as_deref_mut()
            {
                let mut child_path = Vec::with_capacity(branch_path.len() + 1);
                child_path.extend_from_slice(branch_path);
                child_path.push(nib);
                nodes.push((Nibbles::from_hex(child_path), leaf_rlp));
            }
            children[usize::from(nib)] = cref;
        } else {
            let next_depth =
                common_nibble_prefix_len(&group[0].0, &group[group.len() - 1].0, depth + 1);
            let next_branch_path: Vec<u8> =
                (0..next_depth).map(|i| nibble_at(&group[0].0, i)).collect();
            let sub_ref = build_branch_at_depth(
                group,
                next_depth,
                &next_branch_path,
                out_nodes.as_deref_mut(),
            );
            if next_depth == depth + 1 {
                children[usize::from(nib)] = sub_ref;
            } else {
                let ext_rlp = encode_extension_rlp(&next_branch_path[depth + 1..], &sub_ref);
                let ext_ref = HistoricalChildRef::from_rlp(&ext_rlp);
                if matches!(ext_ref, HistoricalChildRef::Hash(_))
                    && let Some(nodes) = out_nodes.as_deref_mut()
                {
                    let mut child_path = Vec::with_capacity(branch_path.len() + 1);
                    child_path.extend_from_slice(branch_path);
                    child_path.push(nib);
                    nodes.push((Nibbles::from_hex(child_path), ext_rlp));
                }
                children[usize::from(nib)] = ext_ref;
            }
        }
    }

    let branch_rlp = encode_branch_rlp(&children);
    let branch_ref = HistoricalChildRef::from_rlp(&branch_rlp);
    if matches!(branch_ref, HistoricalChildRef::Hash(_))
        && let Some(nodes) = out_nodes
    {
        nodes.push((Nibbles::from_hex(branch_path.to_vec()), branch_rlp));
    }
    branch_ref
}

/// Monoidally combines 16 child [`HistoricalSubtree`] summaries at `prefix` (`0..=63` nibbles),
/// emitting every non-inline (`>= 32 B`) MPT node created at this level into `out_nodes`.
///
/// Automatically preserves branch collapse: 0 non-empty children yield `Empty`, 1 non-empty child
/// propagates upward without creating an invalid 1-child branch, and `>= 2` non-empty children
/// materialize a canonical `BranchNode` at `prefix`.
pub fn combine_16_subtrees(
    prefix: &[u8],
    children: &[HistoricalSubtree; 16],
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> Result<HistoricalSubtree, StoreError> {
    let mut non_empty_count = 0usize;
    let mut single_idx = 0usize;
    for (i, c) in children.iter().enumerate() {
        if !c.is_empty() {
            non_empty_count += 1;
            single_idx = i;
        }
    }
    if non_empty_count == 0 {
        return Ok(HistoricalSubtree::Empty);
    }
    if non_empty_count == 1 {
        return Ok(children[single_idx].clone());
    }

    let depth = prefix.len();
    let mut branch_children: [HistoricalChildRef; 16] =
        std::array::from_fn(|_| HistoricalChildRef::Empty);

    for (i, child) in children.iter().enumerate() {
        let mut child_path = Vec::with_capacity(depth + 1);
        child_path.extend_from_slice(prefix);
        child_path.push(i as u8);

        match child {
            HistoricalSubtree::Empty => {}
            HistoricalSubtree::Singleton { key } => {
                let value_rlp = lookup_singleton(*key)?;
                let all_nibs = h256_to_nibbles(key);
                let leaf_rlp = encode_leaf_rlp(&all_nibs[depth + 1..], &value_rlp);
                let cref = HistoricalChildRef::from_rlp(&leaf_rlp);
                if matches!(cref, HistoricalChildRef::Hash(_)) {
                    out_nodes.push((Nibbles::from_hex(child_path), leaf_rlp));
                }
                branch_children[i] = cref;
            }
            HistoricalSubtree::Branch {
                branch_path,
                branch_ref,
            } => {
                if branch_path.len() < depth + 1 {
                    return Err(StoreError::Custom(format!(
                        "invalid child branch_path len {} at parent depth {}",
                        branch_path.len(),
                        depth
                    )));
                }
                if branch_path.len() == depth + 1 {
                    branch_children[i] = branch_ref.clone();
                } else {
                    let ext_rlp = encode_extension_rlp(&branch_path[depth + 1..], branch_ref);
                    let ext_ref = HistoricalChildRef::from_rlp(&ext_rlp);
                    if matches!(ext_ref, HistoricalChildRef::Hash(_)) {
                        out_nodes.push((Nibbles::from_hex(child_path), ext_rlp));
                    }
                    branch_children[i] = ext_ref;
                }
            }
        }
    }

    let branch_rlp = encode_branch_rlp(&branch_children);
    let branch_ref = HistoricalChildRef::from_rlp(&branch_rlp);
    if matches!(branch_ref, HistoricalChildRef::Hash(_)) {
        out_nodes.push((Nibbles::from_hex(prefix.to_vec()), branch_rlp));
    }
    Ok(HistoricalSubtree::Branch {
        branch_path: prefix.to_vec(),
        branch_ref,
    })
}

/// Converts a top-level (`prefix = []`) [`HistoricalSubtree`] into its exact Ethereum root hash
/// and ensures the root node RLP is present at `Nibbles::default()` in `out_nodes` (even when the
/// root node RLP is `< 32` bytes).
pub fn finalize_root_summary(
    root_summary: &HistoricalSubtree,
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> Result<H256, StoreError> {
    match root_summary {
        HistoricalSubtree::Empty => Ok(*EMPTY_TRIE_HASH),
        HistoricalSubtree::Singleton { key } => {
            let value_rlp = lookup_singleton(*key)?;
            let all_nibs = h256_to_nibbles(key);
            let leaf_rlp = encode_leaf_rlp(&all_nibs, &value_rlp);
            let root_hash = keccak(&leaf_rlp);
            out_nodes.push((Nibbles::default(), leaf_rlp));
            Ok(root_hash)
        }
        HistoricalSubtree::Branch {
            branch_path,
            branch_ref,
        } => {
            if branch_path.is_empty() {
                match branch_ref {
                    HistoricalChildRef::Empty => Ok(*EMPTY_TRIE_HASH),
                    HistoricalChildRef::Hash(h) => Ok(*h),
                    HistoricalChildRef::Inline(rlp) => {
                        let root_hash = keccak(rlp);
                        out_nodes.push((Nibbles::default(), rlp.clone()));
                        Ok(root_hash)
                    }
                }
            } else {
                let ext_rlp = encode_extension_rlp(branch_path, branch_ref);
                let root_hash = keccak(&ext_rlp);
                out_nodes.push((Nibbles::default(), ext_rlp));
                Ok(root_hash)
            }
        }
    }
}

/// Combines one first-nibble shard (`256` depth-3 summaries for `shard in 0..16`) into its
/// depth-1 [`HistoricalSubtree`], emitting all depth-1 and depth-2 non-inline nodes into
/// `out_nodes`.
pub fn combine_shard_level3(
    shard: u8,
    shard_l3: &[HistoricalSubtree],
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> Result<HistoricalSubtree, StoreError> {
    if shard_l3.len() != NATIVE_BUCKETS_PER_SHARD {
        return Err(StoreError::Custom(format!(
            "expected {NATIVE_BUCKETS_PER_SHARD} buckets in shard {shard:#x}, got {}",
            shard_l3.len()
        )));
    }
    let mut level2: [HistoricalSubtree; 16] = std::array::from_fn(|_| HistoricalSubtree::Empty);
    for (n1, subtree) in level2.iter_mut().enumerate() {
        let base = n1 * 16;
        let children: [HistoricalSubtree; 16] =
            std::array::from_fn(|n2| shard_l3[base + n2].clone());
        *subtree = combine_16_subtrees(&[shard, n1 as u8], &children, lookup_singleton, out_nodes)?;
    }
    combine_16_subtrees(&[shard], &level2, lookup_singleton, out_nodes)
}

/// Combines all 4,096 depth-3 summaries into `(state_root, HistoricalRootSummary)` (and optionally
/// all upper MPT nodes in `out_nodes`).
/// Combines the 16 depth-1 state summaries (`0x0..=0xf`) into `(state_root, HistoricalRootSummary)`.
pub fn combine_level1_to_root(
    level1: &[HistoricalSubtree; 16],
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> Result<(H256, HistoricalRootSummary), StoreError> {
    let root_summary = combine_16_subtrees(&[], level1, lookup_singleton, out_nodes)?;
    let root_hash = finalize_root_summary(&root_summary, lookup_singleton, out_nodes)?;
    let non_empty = level1.iter().filter(|s| !s.is_empty()).count();
    let compact_root = match non_empty {
        0 => HistoricalRootSummary::Empty,
        1 => HistoricalRootSummary::Single(root_summary),
        _ => HistoricalRootSummary::Branch16(Box::new(level1.clone())),
    };
    Ok((root_hash, compact_root))
}

pub fn combine_all_level3_to_root(
    level3: &[HistoricalSubtree],
    lookup_singleton: &mut impl FnMut(H256) -> Result<Vec<u8>, StoreError>,
    out_nodes: &mut Vec<(Nibbles, Vec<u8>)>,
) -> Result<(H256, HistoricalRootSummary), StoreError> {
    if level3.len() != NATIVE_LEVEL3_BUCKETS {
        return Err(StoreError::Custom(format!(
            "expected {NATIVE_LEVEL3_BUCKETS} depth-3 summaries, got {}",
            level3.len()
        )));
    }
    let mut level1: [HistoricalSubtree; 16] = std::array::from_fn(|_| HistoricalSubtree::Empty);
    for shard in 0..16usize {
        let slice =
            &level3[shard * NATIVE_BUCKETS_PER_SHARD..(shard + 1) * NATIVE_BUCKETS_PER_SHARD];
        level1[shard] = combine_shard_level3(shard as u8, slice, lookup_singleton, out_nodes)?;
    }
    combine_level1_to_root(&level1, lookup_singleton, out_nodes)
}

// ============================================================================
// Historical flat prefix merge-join (live EthrexDB snapshot + Archive RocksDB)
// ============================================================================

/// Returns every live `(hashed_address, canonical_account_rlp)` under `prefix_nibbles` as of
/// `reader.target_block`, in strictly ascending `H256` order.
pub fn enumerate_historical_accounts_prefix(
    reader: &HistoryReader,
    prefix_nibbles: &[u8],
) -> Result<Vec<(H256, Vec<u8>)>, StoreError> {
    let mut live_entries: Vec<(H256, Vec<u8>)> = Vec::new();
    let handled = reader.live_snapshot.visit_flat_accounts_prefix(
        prefix_nibbles,
        &mut |acct_hash, state: AccountState| {
            live_entries.push((acct_hash, state.encode_to_vec()));
            Ok(())
        },
    )?;
    if !handled {
        return Err(StoreError::Custom(
            "backend does not support native flat account prefix enumeration".to_string(),
        ));
    }

    if reader.target_block >= reader.disk_edge_block {
        return Ok(live_entries);
    }

    let archive_overrides = scan_account_history_prefix(reader, prefix_nibbles)?;
    Ok(merge_live_with_history(live_entries, archive_overrides))
}

/// Returns every live `(hashed_slot, canonical_u256_rlp)` of `hashed_address` under
/// `prefix_nibbles` as of `reader.target_block`, in strictly ascending `H256` order.
pub fn enumerate_historical_storage_prefix(
    reader: &HistoryReader,
    hashed_address: H256,
    prefix_nibbles: &[u8],
) -> Result<Vec<(H256, Vec<u8>)>, StoreError> {
    let mut live_entries: Vec<(H256, Vec<u8>)> = Vec::new();
    let handled = reader.live_snapshot.visit_flat_storage_prefix(
        hashed_address,
        prefix_nibbles,
        &mut |slot_hash, val| {
            if !val.is_zero() {
                live_entries.push((slot_hash, val.encode_to_vec()));
            }
            Ok(())
        },
    )?;
    if !handled {
        return Err(StoreError::Custom(
            "backend does not support native flat storage prefix enumeration".to_string(),
        ));
    }

    if reader.target_block >= reader.disk_edge_block {
        return Ok(live_entries);
    }

    let archive_overrides = scan_storage_history_prefix(reader, hashed_address, prefix_nibbles)?;
    Ok(merge_live_with_history(live_entries, archive_overrides))
}

/// 2-way merge-join of strictly sorted `live` entries at `disk_edge_block` with strictly sorted
/// reverse-diff overrides (first change in `(target_block, disk_edge_block]`).
fn merge_live_with_history(
    live: Vec<(H256, Vec<u8>)>,
    overrides: Vec<(H256, Option<Vec<u8>>)>,
) -> Vec<(H256, Vec<u8>)> {
    if overrides.is_empty() {
        return live;
    }
    let mut out = Vec::with_capacity(live.len());
    let mut li = live.into_iter().peekable();
    let mut oi = overrides.into_iter().peekable();
    while let (Some((lk, _)), Some((ok, _))) = (li.peek(), oi.peek()) {
        match lk.cmp(ok) {
            Ordering::Less => {
                out.push(li.next().expect("peeked"));
            }
            Ordering::Equal => {
                let _ = li.next();
                if let (k, Some(v)) = oi.next().expect("peeked") {
                    out.push((k, v));
                }
            }
            Ordering::Greater => {
                if let (k, Some(v)) = oi.next().expect("peeked") {
                    out.push((k, v));
                }
            }
        }
    }
    out.extend(li);
    for (k, v_opt) in oi {
        if let Some(v) = v_opt {
            out.push((k, v));
        }
    }
    out
}

fn prefix_h256_bounds(prefix_nibbles: &[u8]) -> (H256, H256) {
    let mut lo = [0u8; 32];
    let mut hi = [0xffu8; 32];
    for (i, &nib) in prefix_nibbles.iter().enumerate() {
        if (i & 1) == 0 {
            lo[i >> 1] = nib << 4;
            hi[i >> 1] = (nib << 4) | 0x0f;
        } else {
            lo[i >> 1] |= nib & 0x0f;
            hi[i >> 1] = (hi[i >> 1] & 0xf0) | (nib & 0x0f);
        }
    }
    (H256(lo), H256(hi))
}

fn next_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = bytes.to_vec();
    for b in out.iter_mut().rev() {
        if *b < 0xff {
            *b += 1;
            return Some(out);
        }
        *b = 0;
    }
    None
}

/// A hashed key and the value history gives it, `None` when it did not exist.
type KeyOverride = (H256, Option<Vec<u8>>);

fn merge_segment_overrides(mut layers: Vec<Vec<KeyOverride>>) -> Vec<KeyOverride> {
    if layers.is_empty() {
        return Vec::new();
    }
    if layers.len() == 1 {
        return layers.pop().unwrap_or_default();
    }
    let mut merged = std::collections::BTreeMap::new();
    for layer in layers {
        for (key, val) in layer {
            // Earliest chronological segment wins (including explicit `None` creation).
            merged.entry(key).or_insert(val);
        }
    }
    merged.into_iter().collect()
}

fn scan_account_history_prefix(
    reader: &HistoryReader,
    prefix_nibbles: &[u8],
) -> Result<Vec<KeyOverride>, StoreError> {
    let cf = HistoryCf::AccountFlat;
    let cf_name = history_cf_name(cf);
    let target = reader.target_block;
    let disk_edge = reader.disk_edge_block;

    match reader.schema {
        HistorySchema::V2 => {
            let (lo, hi) = prefix_h256_bounds(prefix_nibbles);
            let mut start = Vec::with_capacity(36);
            start.extend_from_slice(lo.as_bytes());
            start.extend_from_slice(&0u32.to_be_bytes());
            let upper_bound = next_bytes(hi.as_bytes()).map(|upper| {
                let mut ub = Vec::with_capacity(36);
                ub.extend_from_slice(&upper);
                ub.extend_from_slice(&0u32.to_be_bytes());
                ub
            });
            let mut layers: Vec<Vec<(H256, Option<Vec<u8>>)>> = Vec::new();
            reader.archive.for_each_db_after(target, disk_edge, |db| {
                let mut opts = ReadOptions::default();
                opts.set_total_order_seek(true);
                if let Some(ref ub) = upper_bound {
                    opts.set_iterate_upper_bound(ub.clone());
                }
                let mut overrides: Vec<(H256, Option<Vec<u8>>)> = Vec::new();
                let mut seek_buf = [0u8; 36];
                db.with_iterator(cf_name, opts, |it| {
                    it.seek(&start);
                    while it.valid() {
                        let (Some(raw_k), Some(raw_v)) = (it.key(), it.value()) else {
                            break;
                        };
                        if raw_k.len() != 36 {
                            return Err(StoreError::Custom(format!(
                                "unexpected V2 account flat history key length {}",
                                raw_k.len()
                            )));
                        }
                        let acct = H256::from_slice(&raw_k[..32]);
                        if acct > hi {
                            break;
                        }
                        let block = u64::from(u32::from_be_bytes(
                            raw_k[32..36].try_into().expect("4 bytes"),
                        ));
                        if block <= target {
                            // Seek directly to `(acct, target + 1)` to skip all <= target rows for
                            // hot accounts in O(log N) instead of linear scanning.
                            if let Some(next_blk) =
                                target.checked_add(1).and_then(|b| u32::try_from(b).ok())
                            {
                                seek_buf[..32].copy_from_slice(acct.as_bytes());
                                seek_buf[32..36].copy_from_slice(&next_blk.to_be_bytes());
                                it.seek(seek_buf);
                                continue;
                            }
                        } else if block <= disk_edge {
                            let val = decode_history_value_for(cf, raw_v)?;
                            overrides.push((acct, val));
                        }
                        // Jump directly to the next account key, skipping all remaining later history
                        // rows for this account.
                        let Some(next_acct) = next_bytes(acct.as_bytes()) else {
                            break;
                        };
                        seek_buf[..32].copy_from_slice(&next_acct);
                        seek_buf[32..36].copy_from_slice(&0u32.to_be_bytes());
                        it.seek(seek_buf);
                    }
                    Ok(())
                })?;
                if !overrides.is_empty() {
                    layers.push(overrides);
                }
                Ok(true)
            })?;
            Ok(merge_segment_overrides(layers))
        }
        HistorySchema::V1 => {
            let upper_bound = if !prefix_nibbles.is_empty() {
                next_bytes(prefix_nibbles)
            } else {
                None
            };
            let mut layers: Vec<Vec<(H256, Option<Vec<u8>>)>> = Vec::new();
            reader.archive.for_each_db_after(target, disk_edge, |db| {
                let mut opts = ReadOptions::default();
                opts.set_total_order_seek(true);
                if let Some(ref upper) = upper_bound {
                    opts.set_iterate_upper_bound(upper.clone());
                }
                let mut overrides: Vec<(H256, Option<Vec<u8>>)> = Vec::new();
                let mut resolved_key: Option<H256> = None;
                db.with_iterator(cf_name, opts, |it| {
                    it.seek(prefix_nibbles);
                    while it.valid() {
                        let (Some(raw_k), Some(raw_v)) = (it.key(), it.value()) else {
                            break;
                        };
                        let Some((on_disk_key, block)) = decode_history_key(raw_k) else {
                            return Err(StoreError::Custom(
                                "malformed V1 account history key".into(),
                            ));
                        };
                        if !on_disk_key.starts_with(prefix_nibbles) {
                            break;
                        }
                        let acct = decode_unpacked_leaf_hash(on_disk_key)?;
                        if resolved_key != Some(acct) && block > target && block <= disk_edge {
                            let val = decode_history_value_for(cf, raw_v)?;
                            overrides.push((acct, val));
                            resolved_key = Some(acct);
                        }
                        it.next();
                    }
                    Ok(())
                })?;
                if !overrides.is_empty() {
                    layers.push(overrides);
                }
                Ok(true)
            })?;
            Ok(merge_segment_overrides(layers))
        }
    }
}

fn scan_storage_history_prefix(
    reader: &HistoryReader,
    hashed_address: H256,
    prefix_nibbles: &[u8],
) -> Result<Vec<KeyOverride>, StoreError> {
    let cf = HistoryCf::StorageFlat;
    let cf_name = history_cf_name(cf);
    let target = reader.target_block;
    let disk_edge = reader.disk_edge_block;

    match reader.schema {
        HistorySchema::V2 => {
            let (lo, hi) = prefix_h256_bounds(prefix_nibbles);
            let mut start = Vec::with_capacity(68);
            start.extend_from_slice(hashed_address.as_bytes());
            start.extend_from_slice(lo.as_bytes());
            start.extend_from_slice(&0u32.to_be_bytes());
            let mut end_prefix = Vec::with_capacity(64);
            end_prefix.extend_from_slice(hashed_address.as_bytes());
            end_prefix.extend_from_slice(hi.as_bytes());
            let upper_bound = next_bytes(&end_prefix).map(|upper| {
                let mut ub = Vec::with_capacity(68);
                ub.extend_from_slice(&upper);
                ub.extend_from_slice(&0u32.to_be_bytes());
                ub
            });
            let mut layers: Vec<Vec<(H256, Option<Vec<u8>>)>> = Vec::new();
            reader.archive.for_each_db_after(target, disk_edge, |db| {
                let mut opts = ReadOptions::default();
                opts.set_total_order_seek(true);
                if let Some(ref ub) = upper_bound {
                    opts.set_iterate_upper_bound(ub.clone());
                }
                let mut overrides: Vec<(H256, Option<Vec<u8>>)> = Vec::new();
                let mut seek_buf = [0u8; 68];
                seek_buf[..32].copy_from_slice(hashed_address.as_bytes());
                db.with_iterator(cf_name, opts, |it| {
                    it.seek(&start);
                    while it.valid() {
                        let (Some(raw_k), Some(raw_v)) = (it.key(), it.value()) else {
                            break;
                        };
                        if raw_k.len() != 68 {
                            return Err(StoreError::Custom(format!(
                                "unexpected V2 storage flat history key length {}",
                                raw_k.len()
                            )));
                        }
                        let acct = H256::from_slice(&raw_k[..32]);
                        if acct != hashed_address {
                            break;
                        }
                        let slot = H256::from_slice(&raw_k[32..64]);
                        if slot > hi {
                            break;
                        }
                        let block = u64::from(u32::from_be_bytes(
                            raw_k[64..68].try_into().expect("4 bytes"),
                        ));
                        if block <= target {
                            if let Some(next_blk) =
                                target.checked_add(1).and_then(|b| u32::try_from(b).ok())
                            {
                                seek_buf[32..64].copy_from_slice(slot.as_bytes());
                                seek_buf[64..68].copy_from_slice(&next_blk.to_be_bytes());
                                it.seek(seek_buf);
                                continue;
                            }
                        } else if block <= disk_edge {
                            let val = decode_history_value_for(cf, raw_v)?;
                            overrides.push((slot, val));
                        }
                        let Some(next_slot) = next_bytes(slot.as_bytes()) else {
                            break;
                        };
                        seek_buf[32..64].copy_from_slice(&next_slot);
                        seek_buf[64..68].copy_from_slice(&0u32.to_be_bytes());
                        it.seek(seek_buf);
                    }
                    Ok(())
                })?;
                if !overrides.is_empty() {
                    layers.push(overrides);
                }
                Ok(true)
            })?;
            Ok(merge_segment_overrides(layers))
        }
        HistorySchema::V1 => {
            let mut start = Vec::with_capacity(66 + prefix_nibbles.len());
            for i in 0..64 {
                start.push(nibble_at(&hashed_address, i));
            }
            start.push(16);
            start.push(17);
            start.extend_from_slice(prefix_nibbles);
            let upper_bound = next_bytes(&start);
            let mut layers: Vec<Vec<(H256, Option<Vec<u8>>)>> = Vec::new();
            reader.archive.for_each_db_after(target, disk_edge, |db| {
                let mut opts = ReadOptions::default();
                opts.set_total_order_seek(true);
                if let Some(ref upper) = upper_bound {
                    opts.set_iterate_upper_bound(upper.clone());
                }
                let mut overrides: Vec<(H256, Option<Vec<u8>>)> = Vec::new();
                let mut resolved_slot: Option<H256> = None;
                db.with_iterator(cf_name, opts, |it| {
                    it.seek(&start);
                    while it.valid() {
                        let (Some(raw_k), Some(raw_v)) = (it.key(), it.value()) else {
                            break;
                        };
                        let Some((on_disk_key, block)) = decode_history_key(raw_k) else {
                            return Err(StoreError::Custom(
                                "malformed V1 storage history key".into(),
                            ));
                        };
                        if !on_disk_key.starts_with(&start) {
                            break;
                        }
                        if on_disk_key.len() != 131 {
                            return Err(StoreError::Custom(format!(
                                "malformed V1 storage history key length {}",
                                on_disk_key.len()
                            )));
                        }
                        let slot = decode_unpacked_leaf_hash(&on_disk_key[66..131])?;
                        if resolved_slot != Some(slot) && block > target && block <= disk_edge {
                            let val = decode_history_value_for(cf, raw_v)?;
                            overrides.push((slot, val));
                            resolved_slot = Some(slot);
                        }
                        it.next();
                    }
                    Ok(())
                })?;
                if !overrides.is_empty() {
                    layers.push(overrides);
                }
                Ok(true)
            })?;
            Ok(merge_segment_overrides(layers))
        }
    }
}

fn decode_unpacked_leaf_hash(on_disk_key: &[u8]) -> Result<H256, StoreError> {
    if on_disk_key.len() != 65 || on_disk_key[64] != 16 {
        return Err(StoreError::Custom(format!(
            "unexpected unpacked flat key len {}",
            on_disk_key.len()
        )));
    }
    let mut bytes = [0u8; 32];
    for (i, pair) in on_disk_key[..64].as_chunks::<2>().0.iter().enumerate() {
        if pair[0] > 0x0f || pair[1] > 0x0f {
            return Err(StoreError::Custom("invalid nibble in flat key".into()));
        }
        bytes[i] = (pair[0] << 4) | pair[1];
    }
    Ok(H256(bytes))
}

// ============================================================================
// Archive RocksDB commitment readers + Lazy NativeSparseTries / TrieDB
// ============================================================================

/// Finds the nearest complete [`MerkleCheckpointManifest`] to `target_block` (`<= disk_edge`),
/// preferring the closer block (earlier on a tie). Returns `None` if no native checkpoint exists.
pub fn find_nearest_merkle_checkpoint(
    archive: &ArchiveSnapshot,
    target_block: BlockNumber,
    disk_edge_block: BlockNumber,
) -> Result<Option<MerkleCheckpointManifest>, StoreError> {
    let decode_checked = |k: &[u8],
                          val: &[u8]|
     -> Result<Option<MerkleCheckpointManifest>, StoreError> {
        if k.len() != 8 {
            return Err(StoreError::Custom(format!(
                "malformed MERKLE_CHECKPOINTS key length {}",
                k.len()
            )));
        }
        let k_block = u64::from_be_bytes(k.try_into().expect("8 bytes"));
        if k_block > disk_edge_block {
            return Ok(None);
        }
        let m = MerkleCheckpointManifest::decode(val)?;
        if m.block_number != k_block {
            return Err(StoreError::Custom(format!(
                "MERKLE_CHECKPOINTS manifest block {} does not match key block {k_block}",
                m.block_number
            )));
        }
        if usize::from(m.anchor_depth) != NATIVE_ANCHOR_DEPTH {
            return Err(StoreError::Custom(format!(
                "unsupported MERKLE_CHECKPOINTS anchor_depth {} at block {} (expected {NATIVE_ANCHOR_DEPTH})",
                m.anchor_depth, m.block_number
            )));
        }
        Ok(Some(m))
    };

    let mut best: Option<MerkleCheckpointManifest> = None;
    let consider = |best: &mut Option<MerkleCheckpointManifest>, m: MerkleCheckpointManifest| {
        let take = match best {
            None => true,
            Some(prev) => {
                let d_new = m.block_number.abs_diff(target_block);
                let d_old = prev.block_number.abs_diff(target_block);
                d_new < d_old || (d_new == d_old && m.block_number < prev.block_number)
            }
        };
        if take {
            *best = Some(m);
        }
    };
    archive.for_each_db_in_order(|db, _| {
        db.with_iterator(MERKLE_CHECKPOINTS, ReadOptions::default(), |it| {
            // Check checkpoint <= target_block.
            it.seek_for_prev(target_block.to_be_bytes());
            if it.valid()
                && let (Some(k), Some(val)) = (it.key(), it.value())
                && let Some(m) = decode_checked(k, val)?
            {
                consider(&mut best, m);
            }
            // Check checkpoint >= target_block (up to disk_edge_block).
            it.seek(target_block.to_be_bytes());
            if it.valid()
                && let (Some(k), Some(val)) = (it.key(), it.value())
                && let Some(m) = decode_checked(k, val)?
            {
                consider(&mut best, m);
            }
            Ok(())
        })
    })?;
    Ok(best)
}

/// Loads one first-nibble shard (`256` depth-3 summaries) of `checkpoint` from
/// [`MERKLE_STATE_HISTORY`].
pub fn load_checkpoint_state_shard(
    archive: &ArchiveSnapshot,
    checkpoint: BlockNumber,
    shard: u8,
) -> Result<Option<Vec<HistoricalSubtree>>, StoreError> {
    let key = state_shard_key(checkpoint, shard);
    let Some(bytes) = archive.get_for_block(MERKLE_STATE_HISTORY, checkpoint, &key)? else {
        return Ok(None);
    };
    decode_state_shard(&bytes).map(Some)
}

/// Resolves the [`HistoricalRootSummary`] for `block_number`, following [`HistoricalRootSummary::SameAsParent`]
/// pointers backwards within `MERKLE_BLOCK_ROOT`, bounded below by `lowest_block`.
pub fn load_block_root_summary(
    archive: &ArchiveSnapshot,
    block_number: BlockNumber,
    lowest_block: BlockNumber,
) -> Result<Option<HistoricalRootSummary>, StoreError> {
    let mut cur = block_number;
    loop {
        let Some(bytes) = archive.get_for_block(MERKLE_BLOCK_ROOT, cur, &cur.to_be_bytes())? else {
            return Ok(None);
        };
        let summary = HistoricalRootSummary::decode(&bytes)?;
        match summary {
            HistoricalRootSummary::SameAsParent => {
                if cur <= lowest_block {
                    return Err(StoreError::Custom(format!(
                        "archive base block {cur} cannot have SameAsParent root summary"
                    )));
                }
                cur -= 1;
            }
            other => return Ok(Some(other)),
        }
    }
}

/// Accumulates the exact 4,096-bit dirty-bucket mask across `(low, high]` from
/// [`MERKLE_DIRTY_PREFIXES`]. Fails closed if any block in `(low, high]` is missing its record.
pub fn load_dirty_buckets_between(
    archive: &ArchiveSnapshot,
    low: BlockNumber,
    high: BlockNumber,
) -> Result<[u64; 64], StoreError> {
    let mut mask = [0u64; 64];
    if low >= high {
        return Ok(mask);
    }
    let expected_blocks = high - low;
    if !archive.has_segments() {
        let mut seen_blocks = 0u64;
        let mut opts = ReadOptions::default();
        if let Some(upper) = high.checked_add(1) {
            opts.set_iterate_upper_bound(upper.to_be_bytes());
        }
        archive.with_iterator(MERKLE_DIRTY_PREFIXES, opts, |it| {
            it.seek((low + 1).to_be_bytes());
            while it.valid() {
                let (Some(k), Some(v)) = (it.key(), it.value()) else {
                    break;
                };
                if k.len() != 8 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_DIRTY_PREFIXES key len {}",
                        k.len()
                    )));
                }
                let block = u64::from_be_bytes(k.try_into().expect("8 bytes"));
                if block > high {
                    break;
                }
                let dirty = DirtyBucketSet::decode(v)?;
                dirty.merge_into(&mut mask);
                seen_blocks += 1;
                it.next();
            }
            Ok(())
        })?;
        if seen_blocks != expected_blocks {
            return Err(StoreError::Custom(format!(
                "incomplete MERKLE_DIRTY_PREFIXES coverage in ({low}, {high}]: expected {expected_blocks} records, found {seen_blocks}"
            )));
        }
        return Ok(mask);
    }

    let mut per_block: std::collections::BTreeMap<BlockNumber, [u64; 64]> =
        std::collections::BTreeMap::new();
    archive.for_each_db_in_order(|db, seg_bounds| {
        if let Some((seg_start, seg_end)) = seg_bounds
            && (seg_end <= low || seg_start > high)
        {
            return Ok(());
        }
        let mut opts = ReadOptions::default();
        if let Some(upper) = high.checked_add(1) {
            opts.set_iterate_upper_bound(upper.to_be_bytes());
        }
        db.with_iterator(MERKLE_DIRTY_PREFIXES, opts, |it| {
            it.seek((low + 1).to_be_bytes());
            while it.valid() {
                let (Some(k), Some(v)) = (it.key(), it.value()) else {
                    break;
                };
                if k.len() != 8 {
                    return Err(StoreError::Custom(format!(
                        "malformed MERKLE_DIRTY_PREFIXES key len {}",
                        k.len()
                    )));
                }
                let block = u64::from_be_bytes(k.try_into().expect("8 bytes"));
                if block > high {
                    break;
                }
                let dirty = DirtyBucketSet::decode(v)?;
                let mut block_mask = [0u64; 64];
                dirty.merge_into(&mut block_mask);
                if let Some(existing) = per_block.insert(block, block_mask)
                    && existing != block_mask
                {
                    return Err(StoreError::Custom(format!(
                        "conflicting MERKLE_DIRTY_PREFIXES records across segments at block {block}"
                    )));
                }
                it.next();
            }
            Ok(())
        })
    })?;
    if per_block.len() as u64 != expected_blocks {
        return Err(StoreError::Custom(format!(
            "incomplete MERKLE_DIRTY_PREFIXES coverage across segments in ({low}, {high}]: expected {expected_blocks} records, found {}",
            per_block.len()
        )));
    }
    for block_mask in per_block.values() {
        for (dst, src) in mask.iter_mut().zip(block_mask.iter()) {
            *dst |= *src;
        }
    }
    Ok(mask)
}

#[inline]
fn is_bucket_dirty(mask: &[u64; 64], bucket_idx: usize) -> bool {
    (mask[bucket_idx >> 6] & (1u64 << (bucket_idx & 63))) != 0
}

type NodeMap = SeededHashMap<Nibbles, Vec<u8>>;

const MAX_SHARED_RESOLVED_SHARDS: usize = 128;
const MAX_SHARED_BUCKETS: usize = 256;
const MAX_SHARED_STORAGE_TRIES: usize = 128;
const MAX_SHARED_SHARD_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHARED_BUCKET_BYTES: usize = 8 * 1024 * 1024;
const MAX_SHARED_STORAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SINGLE_STORAGE_ENTRY_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOCAL_BUCKETS: usize = 256;
const MAX_LOCAL_VERIFIED_STORAGE_ROOTS: usize = 1024;
const MAX_LOCAL_STORAGE_BUCKETS: usize = 8;
const MAX_LOCAL_STORAGE_BUCKET_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_HISTORICAL_PROOF_BUILDS: usize = 2;
const MAX_HISTORICAL_PROOF_WORKSPACE_BYTES: usize = 256 * 1024 * 1024;

struct ProofBuildGate {
    in_flight: Mutex<usize>,
    cvar: Condvar,
    max_concurrent: usize,
}

impl ProofBuildGate {
    fn new(max_concurrent: usize) -> Self {
        Self {
            in_flight: Mutex::new(0),
            cvar: Condvar::new(),
            max_concurrent: max_concurrent.max(1),
        }
    }

    fn acquire(&self) -> ProofBuildPermit<'_> {
        let mut count = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while *count >= self.max_concurrent {
            count = self
                .cvar
                .wait(count)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *count += 1;
        ProofBuildPermit { gate: self }
    }
}

struct ProofBuildPermit<'a> {
    gate: &'a ProofBuildGate,
}

impl Drop for ProofBuildPermit<'_> {
    fn drop(&mut self) {
        let mut count = self
            .gate
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *count = count.saturating_sub(1);
        self.gate.cvar.notify_one();
    }
}

fn estimate_entries_bytes(entries: &[(H256, Vec<u8>)]) -> usize {
    entries
        .iter()
        .map(|(_, v)| 56usize.saturating_add(v.len()))
        .fold(0usize, usize::saturating_add)
}

fn check_proof_workspace_entries(
    entries: &[(H256, Vec<u8>)],
    context: &str,
) -> Result<(), StoreError> {
    let bytes = estimate_entries_bytes(entries);
    if bytes > MAX_HISTORICAL_PROOF_WORKSPACE_BYTES {
        return Err(StoreError::Custom(format!(
            "historical proof workspace memory budget exceeded while rebuilding {context}: \
             {bytes} bytes > {MAX_HISTORICAL_PROOF_WORKSPACE_BYTES} byte cap"
        )));
    }
    Ok(())
}

/// Depth-2 chunked representation for large historical storage tries whose full node map exceeds
/// [`MAX_SINGLE_STORAGE_ENTRY_BYTES`]. Retains only the verified depth-0/depth-1 upper nodes and
/// the 256 verified depth-2 subtree summaries (~20 KiB total), reconstructing individual 1/256th
/// depth-2 buckets lazily on demand.
pub struct ChunkedStorageTrie {
    upper_nodes: NodeMap,
    level2_summaries: Box<[HistoricalSubtree; 256]>,
}

/// Verified historical storage trie representation cached across requests.
#[derive(Clone)]
pub enum ResolvedStorageTrie {
    /// Complete verified storage trie node map (small/medium contracts `<= 4 MiB`).
    Full(Arc<NodeMap>),
    /// Compact verified upper nodes + 256 depth-2 summaries for large contracts (`> 4 MiB`).
    Chunked(Arc<ChunkedStorageTrie>),
}

fn estimate_resolved_storage_bytes(resolved: &ResolvedStorageTrie) -> usize {
    match resolved {
        ResolvedStorageTrie::Full(map) => estimate_node_map_bytes(map),
        ResolvedStorageTrie::Chunked(chunked) => {
            estimate_node_map_bytes(&chunked.upper_nodes).saturating_add(256 * 64)
        }
    }
}

fn estimate_node_map_bytes(map: &NodeMap) -> usize {
    map.iter()
        .map(|(k, v)| k.len() + v.len() + 64)
        .sum::<usize>()
        .max(64)
}

fn estimate_resolved_shard_bytes(shard: &ResolvedShard) -> usize {
    shard.level3.len() * 64 + estimate_node_map_bytes(&shard.upper_nodes)
}

struct BoundedCache<K, V> {
    cap: usize,
    max_bytes: usize,
    used_bytes: usize,
    map: SeededHashMap<K, (V, usize)>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(cap: usize, max_bytes: usize) -> Self {
        Self {
            cap: cap.max(1),
            max_bytes: max_bytes.max(1),
            used_bytes: 0,
            map: SeededHashMap::default(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &K) -> Option<V> {
        self.map.get(key).map(|(v, _)| v.clone())
    }

    fn insert(&mut self, key: K, val: V, bytes: usize) {
        if bytes > self.max_bytes {
            return;
        }
        if let Some((existing, old_bytes)) = self.map.get_mut(&key) {
            self.used_bytes = self
                .used_bytes
                .saturating_sub(*old_bytes)
                .saturating_add(bytes);
            *existing = val;
            *old_bytes = bytes;
            let mut deferred = 0usize;
            while self.used_bytes > self.max_bytes && deferred < self.order.len() {
                if let Some(candidate) = self.order.pop_front() {
                    if candidate == key {
                        self.order.push_back(candidate);
                        deferred += 1;
                    } else if let Some((_, evicted_bytes)) = self.map.remove(&candidate) {
                        self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
                    }
                } else {
                    break;
                }
            }
            return;
        }
        while self.map.len() >= self.cap || self.used_bytes.saturating_add(bytes) > self.max_bytes {
            if let Some(evicted) = self.order.pop_front() {
                if let Some((_, evicted_bytes)) = self.map.remove(&evicted) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
                }
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, (val, bytes));
        self.used_bytes = self.used_bytes.saturating_add(bytes);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.used_bytes = 0;
    }
}

/// Cache epoch, block, authenticated root and the shard, bucket or account read under it.
type ReadCacheKey<T> = (u64, BlockNumber, H256, T);

/// Shared, byte-bounded cross-request read cache for cryptographically verified native sparse
/// Merkle shards, depth-3 account buckets, and historical storage tries.
///
/// Entries are ONLY inserted AFTER cryptographic commitment verification succeeds against the
/// block's authenticated `state_root` / `storage_root`. Keyed by `(epoch, ...)` and explicitly
/// invalidated whenever the archive truncates, rolls back, or prepends backfill history.
pub struct NativeMerkleReadCache {
    epoch: AtomicU64,
    resolved_shards: Mutex<BoundedCache<ReadCacheKey<u8>, Arc<ResolvedShard>>>,
    buckets: Mutex<BoundedCache<ReadCacheKey<u16>, Arc<NodeMap>>>,
    storage_tries: Mutex<BoundedCache<ReadCacheKey<H256>, ResolvedStorageTrie>>,
    proof_build_gate: ProofBuildGate,
    shard_hits: AtomicU64,
    bucket_hits: AtomicU64,
    storage_hits: AtomicU64,
}

impl Default for NativeMerkleReadCache {
    fn default() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            resolved_shards: Mutex::new(BoundedCache::new(
                MAX_SHARED_RESOLVED_SHARDS,
                MAX_SHARED_SHARD_BYTES,
            )),
            buckets: Mutex::new(BoundedCache::new(
                MAX_SHARED_BUCKETS,
                MAX_SHARED_BUCKET_BYTES,
            )),
            storage_tries: Mutex::new(BoundedCache::new(
                MAX_SHARED_STORAGE_TRIES,
                MAX_SHARED_STORAGE_BYTES,
            )),
            proof_build_gate: ProofBuildGate::new(MAX_CONCURRENT_HISTORICAL_PROOF_BUILDS),
            shard_hits: AtomicU64::new(0),
            bucket_hits: AtomicU64::new(0),
            storage_hits: AtomicU64::new(0),
        }
    }
}

impl NativeMerkleReadCache {
    /// Invalidates all cached native Merkle artifacts (called on rollback, reorg, or backfill join).
    pub fn invalidate(&self) {
        self.epoch.fetch_add(1, AtomicOrdering::SeqCst);
        self.resolved_shards
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.buckets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.storage_tries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    #[inline]
    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(AtomicOrdering::SeqCst)
    }

    pub fn hits(&self) -> (u64, u64, u64) {
        (
            self.shard_hits.load(AtomicOrdering::Relaxed),
            self.bucket_hits.load(AtomicOrdering::Relaxed),
            self.storage_hits.load(AtomicOrdering::Relaxed),
        )
    }
}

struct ResolvedShard {
    level3: Vec<HistoricalSubtree>,
    upper_nodes: NodeMap,
}

enum CheckpointAnchorSource {
    ArchiveCheckpoint(BlockNumber),
    LiveDiskEdge,
}

struct VerifiedAccountRoot {
    root_nodes: NodeMap,
    /// Verified depth-1 summaries (`None` when the entire trie has <= 1 non-empty shard or is empty).
    depth1: Option<[HistoricalSubtree; 16]>,
    anchor_source: CheckpointAnchorSource,
    dirty_mask: [u64; 64],
    /// Pre-populated shards when no `MERKLE_BLOCK_ROOT` was stored and all 16 shards were
    /// reconstructed upfront to verify `expected_state_root`.
    pre_resolved_shards: Option<[Arc<ResolvedShard>; 16]>,
}

/// Shared lazy historical trie state for one archived block on an inline-Merkle (`EthrexDB` v6)
/// sparse archive.
pub struct NativeSparseTries {
    reader: HistoryReader,
    expected_state_root: H256,
    lowest_block: BlockNumber,
    shared_cache: Arc<NativeMerkleReadCache>,
    cache_epoch: u64,
    root_state: OnceLock<Result<Arc<VerifiedAccountRoot>, String>>,
    shards: [OnceLock<Result<Arc<ResolvedShard>, String>>; 16],
    buckets: Mutex<BoundedCache<u16, Arc<NodeMap>>>,
    verified_storage_roots: Mutex<BoundedCache<H256, H256>>,
}

impl NativeSparseTries {
    pub fn new(reader: HistoryReader, expected_state_root: H256) -> Self {
        let cache = Arc::new(NativeMerkleReadCache::default());
        let epoch = cache.current_epoch();
        Self::with_cache_and_bounds(reader, expected_state_root, 0, cache, epoch)
    }

    pub fn with_cache_and_bounds(
        reader: HistoryReader,
        expected_state_root: H256,
        lowest_block: BlockNumber,
        shared_cache: Arc<NativeMerkleReadCache>,
        cache_epoch: u64,
    ) -> Self {
        Self {
            reader,
            expected_state_root,
            lowest_block,
            shared_cache,
            cache_epoch,
            root_state: OnceLock::new(),
            shards: std::array::from_fn(|_| OnceLock::new()),
            buckets: Mutex::new(BoundedCache::new(
                MAX_LOCAL_BUCKETS,
                MAX_SHARED_BUCKET_BYTES,
            )),
            verified_storage_roots: Mutex::new(BoundedCache::new(
                MAX_LOCAL_VERIFIED_STORAGE_ROOTS,
                MAX_LOCAL_VERIFIED_STORAGE_ROOTS * 64,
            )),
        }
    }

    fn lookup_account_rlp(&self, key: H256) -> Result<Vec<u8>, StoreError> {
        let leaf_key = crate::view::account_leaf_key(key);
        self.reader
            .lookup(HistoryCf::AccountFlat, &leaf_key)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "missing historical account flat value for singleton {key:#x} at block {}",
                    self.reader.target_block
                ))
            })
    }

    fn choose_anchor_source(&self) -> Result<(CheckpointAnchorSource, BlockNumber), StoreError> {
        let target = self.reader.target_block;
        let disk_edge = self.reader.disk_edge_block;
        let nearest_ckpt = find_nearest_merkle_checkpoint(&self.reader.archive, target, disk_edge)?;
        let disk_dist = disk_edge.abs_diff(target);
        match nearest_ckpt {
            Some(m) if m.block_number.abs_diff(target) <= disk_dist => Ok((
                CheckpointAnchorSource::ArchiveCheckpoint(m.block_number),
                m.block_number,
            )),
            _ => Ok((CheckpointAnchorSource::LiveDiskEdge, disk_edge)),
        }
    }

    fn load_base_shard(
        &self,
        source: &CheckpointAnchorSource,
        shard: u8,
    ) -> Result<Vec<HistoricalSubtree>, StoreError> {
        match source {
            CheckpointAnchorSource::ArchiveCheckpoint(ckpt) => {
                // Never cache raw unverified checkpoint shards in `shared_cache`; only verified
                // `ResolvedShard`s (checked against `expected_shard_summary`) enter `shared_cache`.
                load_checkpoint_state_shard(&self.reader.archive, *ckpt, shard)?.ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing MERKLE_STATE_HISTORY shard {shard:#x} for checkpoint {ckpt}"
                    ))
                })
            }
            CheckpointAnchorSource::LiveDiskEdge => {
                let all = self
                    .reader
                    .live_snapshot
                    .extract_v6_state_level3_anchors()?
                    .ok_or_else(|| {
                        StoreError::Custom(
                            "live snapshot does not expose v6 depth-3 anchors".to_string(),
                        )
                    })?;
                if all.len() != NATIVE_LEVEL3_BUCKETS {
                    return Err(StoreError::Custom(format!(
                        "unexpected live depth-3 anchor count {}",
                        all.len()
                    )));
                }
                let start = usize::from(shard) * NATIVE_BUCKETS_PER_SHARD;
                Ok(all[start..start + NATIVE_BUCKETS_PER_SHARD]
                    .iter()
                    .map(HistoricalSubtree::from)
                    .collect())
            }
        }
    }

    fn build_shard(
        &self,
        source: &CheckpointAnchorSource,
        dirty_mask: &[u64; 64],
        shard: u8,
        expected_shard_summary: Option<&HistoricalSubtree>,
    ) -> Result<Arc<ResolvedShard>, StoreError> {
        let resolved_key = (
            self.cache_epoch,
            self.reader.target_block,
            self.expected_state_root,
            shard,
        );
        if expected_shard_summary.is_some()
            && let Some(hit) = self
                .shared_cache
                .resolved_shards
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&resolved_key)
        {
            self.shared_cache
                .shard_hits
                .fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(hit);
        }

        let mut l3 = self.load_base_shard(source, shard)?;
        let base_bucket = usize::from(shard) * NATIVE_BUCKETS_PER_SHARD;
        let dirty_indices: Vec<usize> = (0..NATIVE_BUCKETS_PER_SHARD)
            .filter(|&off| is_bucket_dirty(dirty_mask, base_bucket + off))
            .collect();

        if !dirty_indices.is_empty() {
            let _permit = self.shared_cache.proof_build_gate.acquire();
            // Compute only the compact 40-byte depth-3 commitments for dirty buckets; never
            // materialize or retain full NodeMaps for unrequested sibling buckets in memory.
            for &off in &dirty_indices {
                let b3 = base_bucket + off;
                let p3 = prefix_3_nibbles(b3);
                let entries = enumerate_historical_accounts_prefix(&self.reader, &p3)?;
                check_proof_workspace_entries(&entries, &format!("account bucket {b3:#05x}"))?;
                l3[off] = build_bucket_mpt_summary_only(&p3, &entries);
            }
        }

        let mut upper_vec = Vec::new();
        let shard_summary = combine_shard_level3(
            shard,
            &l3,
            &mut |k| self.lookup_account_rlp(k),
            &mut upper_vec,
        )?;
        if let Some(expected) = expected_shard_summary
            && &shard_summary != expected
        {
            return Err(StoreError::Custom(format!(
                "native sparse shard {shard:#x} commitment mismatch at block {}",
                self.reader.target_block
            )));
        }
        let resolved = Arc::new(ResolvedShard {
            level3: l3,
            upper_nodes: upper_vec.into_iter().collect(),
        });
        // Only publish verified shards to the shared cross-request cache after cryptographic
        // commitment verification passed.
        if expected_shard_summary.is_some() && self.shared_cache.current_epoch() == self.cache_epoch
        {
            let shard_bytes = estimate_resolved_shard_bytes(&resolved);
            self.shared_cache
                .resolved_shards
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(resolved_key, Arc::clone(&resolved), shard_bytes);
        }
        Ok(resolved)
    }

    fn init_root(&self) -> Result<Arc<VerifiedAccountRoot>, StoreError> {
        let res = self
            .root_state
            .get_or_init(|| self.init_root_inner().map_err(|e| e.to_string()));
        res.clone().map_err(StoreError::Custom)
    }

    fn init_root_inner(&self) -> Result<Arc<VerifiedAccountRoot>, StoreError> {
        if self.expected_state_root == *EMPTY_TRIE_HASH {
            return Ok(Arc::new(VerifiedAccountRoot {
                root_nodes: NodeMap::default(),
                depth1: None,
                anchor_source: CheckpointAnchorSource::LiveDiskEdge,
                dirty_mask: [0u64; 64],
                pre_resolved_shards: None,
            }));
        }

        let (anchor_source, anchor_block) = self.choose_anchor_source()?;
        let low = self.reader.target_block.min(anchor_block);
        let high = self.reader.target_block.max(anchor_block);
        let dirty_mask = load_dirty_buckets_between(&self.reader.archive, low, high)?;

        // Fast path: if per-block root summary exists in MERKLE_BLOCK_ROOT, verify it against
        // `expected_state_root` immediately and resolve shards lazily on demand (16x less work!).
        if let Some(block_root) = load_block_root_summary(
            &self.reader.archive,
            self.reader.target_block,
            self.lowest_block,
        )? {
            let mut root_vec = Vec::new();
            match block_root {
                HistoricalRootSummary::Empty => {
                    return Err(StoreError::Custom(format!(
                        "block {} root summary is Empty but expected non-empty state_root {:#x}",
                        self.reader.target_block, self.expected_state_root
                    )));
                }
                HistoricalRootSummary::Single(sub) => {
                    let computed = finalize_root_summary(
                        &sub,
                        &mut |k| self.lookup_account_rlp(k),
                        &mut root_vec,
                    )?;
                    if computed != self.expected_state_root {
                        return Err(StoreError::Custom(format!(
                            "block {} root summary hash {computed:#x} != expected {:#x}",
                            self.reader.target_block, self.expected_state_root
                        )));
                    }
                    let mut d1: [HistoricalSubtree; 16] =
                        std::array::from_fn(|_| HistoricalSubtree::Empty);
                    match &sub {
                        HistoricalSubtree::Singleton { key } => {
                            d1[usize::from(nibble_at(key, 0))] = sub.clone();
                        }
                        HistoricalSubtree::Branch { branch_path, .. } => {
                            if let Some(&first) = branch_path.first() {
                                d1[usize::from(first)] = sub.clone();
                            }
                        }
                        HistoricalSubtree::Empty => {}
                    }
                    return Ok(Arc::new(VerifiedAccountRoot {
                        root_nodes: root_vec.into_iter().collect(),
                        depth1: Some(d1),
                        anchor_source,
                        dirty_mask,
                        pre_resolved_shards: None,
                    }));
                }
                HistoricalRootSummary::Branch16(d1_box) => {
                    let root_sub = combine_16_subtrees(
                        &[],
                        &d1_box,
                        &mut |k| self.lookup_account_rlp(k),
                        &mut root_vec,
                    )?;
                    let computed = finalize_root_summary(
                        &root_sub,
                        &mut |k| self.lookup_account_rlp(k),
                        &mut root_vec,
                    )?;
                    if computed != self.expected_state_root {
                        return Err(StoreError::Custom(format!(
                            "block {} root branch hash {computed:#x} != expected {:#x}",
                            self.reader.target_block, self.expected_state_root
                        )));
                    }
                    return Ok(Arc::new(VerifiedAccountRoot {
                        root_nodes: root_vec.into_iter().collect(),
                        depth1: Some(*d1_box),
                        anchor_source,
                        dirty_mask,
                        pre_resolved_shards: None,
                    }));
                }
                HistoricalRootSummary::SameAsParent => {
                    unreachable!("resolved by load_block_root_summary")
                }
            }
        }

        // Fallback path when MERKLE_BLOCK_ROOT has no entry for this block: reconstruct all 16
        // shards from nearest checkpoint + dirty buckets and verify exact state_root.
        let mut all_shards_vec: Vec<Arc<ResolvedShard>> = Vec::with_capacity(16);
        let mut level1: [HistoricalSubtree; 16] = std::array::from_fn(|_| HistoricalSubtree::Empty);
        for shard in 0..16u8 {
            let resolved = self.build_shard(&anchor_source, &dirty_mask, shard, None)?;
            let mut dummy = Vec::new();
            level1[usize::from(shard)] = combine_shard_level3(
                shard,
                &resolved.level3,
                &mut |k| self.lookup_account_rlp(k),
                &mut dummy,
            )?;
            all_shards_vec.push(resolved);
        }
        let mut root_vec = Vec::new();
        let root_sub = combine_16_subtrees(
            &[],
            &level1,
            &mut |k| self.lookup_account_rlp(k),
            &mut root_vec,
        )?;
        let computed = finalize_root_summary(
            &root_sub,
            &mut |k| self.lookup_account_rlp(k),
            &mut root_vec,
        )?;
        if computed != self.expected_state_root {
            return Err(StoreError::Custom(format!(
                "reconstructed native sparse state root {computed:#x} != expected {:#x} at block {}",
                self.expected_state_root, self.reader.target_block
            )));
        }
        let pre_resolved: [Arc<ResolvedShard>; 16] =
            all_shards_vec.try_into().ok().expect("16 shards");
        Ok(Arc::new(VerifiedAccountRoot {
            root_nodes: root_vec.into_iter().collect(),
            depth1: Some(level1),
            anchor_source,
            dirty_mask,
            pre_resolved_shards: Some(pre_resolved),
        }))
    }

    fn get_shard(
        &self,
        root: &VerifiedAccountRoot,
        shard: u8,
    ) -> Result<Arc<ResolvedShard>, StoreError> {
        if let Some(ref pre) = root.pre_resolved_shards {
            return Ok(Arc::clone(&pre[usize::from(shard)]));
        }
        let expected = root.depth1.as_ref().map(|d1| &d1[usize::from(shard)]);
        let res = self.shards[usize::from(shard)].get_or_init(|| {
            self.build_shard(&root.anchor_source, &root.dirty_mask, shard, expected)
                .map_err(|e| e.to_string())
        });
        res.clone().map_err(StoreError::Custom)
    }

    fn get_or_build_bucket(
        &self,
        shard_state: &ResolvedShard,
        bucket_idx: u16,
    ) -> Result<Arc<NodeMap>, StoreError> {
        {
            let cache = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = cache.get(&bucket_idx) {
                return Ok(existing);
            }
        }
        let shared_key = (
            self.cache_epoch,
            self.reader.target_block,
            self.expected_state_root,
            bucket_idx,
        );
        if let Some(hit) = self
            .shared_cache
            .buckets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&shared_key)
        {
            self.shared_cache
                .bucket_hits
                .fetch_add(1, AtomicOrdering::Relaxed);
            let bytes = estimate_node_map_bytes(&hit);
            self.buckets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(bucket_idx, Arc::clone(&hit), bytes);
            return Ok(hit);
        }
        let _permit = self.shared_cache.proof_build_gate.acquire();
        let p3 = prefix_3_nibbles(usize::from(bucket_idx));
        let entries = enumerate_historical_accounts_prefix(&self.reader, &p3)?;
        check_proof_workspace_entries(&entries, &format!("account bucket {bucket_idx:#05x}"))?;
        let mut nodes_vec = Vec::new();
        let rebuilt_summary = build_bucket_mpt(&p3, &entries, &mut nodes_vec);
        let expected_summary =
            &shard_state.level3[usize::from(bucket_idx) % NATIVE_BUCKETS_PER_SHARD];
        if &rebuilt_summary != expected_summary {
            return Err(StoreError::Custom(format!(
                "native sparse bucket {bucket_idx:#05x} commitment mismatch at block {}",
                self.reader.target_block
            )));
        }
        let map = Arc::new(nodes_vec.into_iter().collect::<NodeMap>());
        let map_bytes = estimate_node_map_bytes(&map);
        if self.shared_cache.current_epoch() == self.cache_epoch {
            self.shared_cache
                .buckets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(shared_key, Arc::clone(&map), map_bytes);
        }
        let mut cache = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        cache.insert(bucket_idx, Arc::clone(&map), map_bytes);
        Ok(map)
    }

    /// Resolves one account-trie node by root-relative `Nibbles` path.
    pub fn get_account_node(&self, path: &Nibbles) -> Result<Option<Vec<u8>>, StoreError> {
        let root = self.init_root()?;
        if let Some(node) = root.root_nodes.get(path) {
            return Ok(Some(node.clone()));
        }
        if path.is_empty() {
            return Ok(None);
        }
        let shard = path.at(0) as u8;
        let shard_state = self.get_shard(&root, shard)?;
        if let Some(node) = shard_state.upper_nodes.get(path) {
            return Ok(Some(node.clone()));
        }
        if path.len() < 3 {
            return Ok(None);
        }
        let bucket_idx = ((path.at(0) << 8) | (path.at(1) << 4) | path.at(2)) as u16;
        let bucket_nodes = self.get_or_build_bucket(&shard_state, bucket_idx)?;
        Ok(bucket_nodes.get(path).cloned())
    }

    /// Authenticates `hashed_address`'s `storage_root` directly from the verified account trie
    /// anchored at `self.expected_state_root` (never trusting unverified raw flat history).
    fn verified_account_storage_root(
        self: &Arc<Self>,
        hashed_address: H256,
    ) -> Result<H256, StoreError> {
        if let Some(root) = self
            .verified_storage_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&hashed_address)
        {
            return Ok(root);
        }
        let acct_trie = ethrex_trie::Trie::open(
            Box::new(NativeAccountTrieDB::new(Arc::clone(self))),
            self.expected_state_root,
        );
        let storage_root = match acct_trie
            .get(hashed_address.as_bytes())
            .map_err(|e| StoreError::Custom(format!("verified account trie lookup failed: {e}")))?
        {
            Some(encoded) if !encoded.is_empty() => {
                use ethrex_rlp::decode::RLPDecode;
                AccountState::decode(&encoded)?.storage_root
            }
            _ => *EMPTY_TRIE_HASH,
        };
        self.verified_storage_roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hashed_address, storage_root, 64);
        Ok(storage_root)
    }

    /// Resolves one storage-trie node for `hashed_address` at `reader.target_block`, verifying the
    /// Resolve and authenticate the storage trie for `hashed_address` against the account's
    /// cryptographically authenticated `storage_root` derived from `self.expected_state_root`
    /// (fail closed). Returns `Ok(None)` when the account has an empty storage root.
    ///
    /// Scans the contract's storage one 1/256th depth-2 bucket at a time under the bounded
    /// historical proof concurrency gate and workspace cap:
    /// - Small/medium contracts (`<= MAX_SINGLE_STORAGE_ENTRY_BYTES`) produce a complete cached
    ///   [`ResolvedStorageTrie::Full`] map in one pass.
    /// - Large contracts (`> MAX_SINGLE_STORAGE_ENTRY_BYTES`) immediately discard intermediate
    ///   node maps and switch to summary-only bucket commitments, returning a compact (~20 KiB)
    ///   [`ResolvedStorageTrie::Chunked`] upper commitment whose individual depth-2 buckets are
    ///   reconstructed and verified lazily on demand.
    pub fn resolve_storage_trie(
        self: &Arc<Self>,
        hashed_address: H256,
    ) -> Result<Option<ResolvedStorageTrie>, StoreError> {
        let expected_storage_root = self.verified_account_storage_root(hashed_address)?;
        if expected_storage_root == *EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let shared_key = (
            self.cache_epoch,
            self.reader.target_block,
            hashed_address,
            expected_storage_root,
        );
        if let Some(hit) = self
            .shared_cache
            .storage_tries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&shared_key)
        {
            self.shared_cache
                .storage_hits
                .fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Some(hit));
        }

        let _permit = self.shared_cache.proof_build_gate.acquire();
        let mut level2_summaries: Box<[HistoricalSubtree; 256]> =
            Box::new(std::array::from_fn(|_| HistoricalSubtree::Empty));
        let mut singletons: SeededHashMap<H256, Vec<u8>> = SeededHashMap::default();
        let mut full_nodes: Option<Vec<(Nibbles, Vec<u8>)>> = Some(Vec::new());
        let mut full_nodes_bytes: usize = 0;

        for b2 in 0..256usize {
            let p2 = [(b2 >> 4) as u8, (b2 & 0x0f) as u8];
            let entries = enumerate_historical_storage_prefix(&self.reader, hashed_address, &p2)?;
            if entries.is_empty() {
                continue;
            }
            check_proof_workspace_entries(
                &entries,
                &format!("storage {hashed_address:#x} bucket {b2:#04x}"),
            )?;
            if entries.len() == 1 {
                singletons.insert(entries[0].0, entries[0].1.clone());
                level2_summaries[b2] = HistoricalSubtree::Singleton { key: entries[0].0 };
                continue;
            }
            if let Some(ref mut nodes_vec) = full_nodes {
                let prev_len = nodes_vec.len();
                level2_summaries[b2] = build_bucket_mpt(&p2, &entries, nodes_vec);
                for (k, v) in &nodes_vec[prev_len..] {
                    full_nodes_bytes = full_nodes_bytes
                        .saturating_add(k.len())
                        .saturating_add(v.len())
                        .saturating_add(64);
                }
                if full_nodes_bytes > MAX_SINGLE_STORAGE_ENTRY_BYTES {
                    // Immediately release buffered node maps and finish the remaining depth-2
                    // buckets in zero-node-map summary-only mode.
                    full_nodes = None;
                }
            } else {
                level2_summaries[b2] = build_bucket_mpt_summary_only(&p2, &entries);
            }
        }

        let mut upper_vec = Vec::new();
        let mut lookup_singleton = |slot_hash: H256| -> Result<Vec<u8>, StoreError> {
            singletons.get(&slot_hash).cloned().ok_or_else(|| {
                StoreError::Custom(format!(
                    "missing singleton storage slot {slot_hash:#x} for {hashed_address:#x}"
                ))
            })
        };
        let mut level1: [HistoricalSubtree; 16] = std::array::from_fn(|_| HistoricalSubtree::Empty);
        for (n0, subtree) in level1.iter_mut().enumerate() {
            let base = n0 * 16;
            let children: [HistoricalSubtree; 16] =
                std::array::from_fn(|n1| level2_summaries[base + n1].clone());
            *subtree = combine_16_subtrees(
                &[n0 as u8],
                &children,
                &mut lookup_singleton,
                &mut upper_vec,
            )?;
        }
        let root_summary =
            combine_16_subtrees(&[], &level1, &mut lookup_singleton, &mut upper_vec)?;
        let computed = finalize_root_summary(&root_summary, &mut lookup_singleton, &mut upper_vec)?;
        if computed != expected_storage_root {
            return Err(StoreError::Custom(format!(
                "native sparse storage root mismatch for {hashed_address:#x} at block {}: \
                 computed {computed:#x} != expected {expected_storage_root:#x}",
                self.reader.target_block
            )));
        }

        let resolved = if let Some(mut nodes_vec) = full_nodes {
            nodes_vec.extend(upper_vec);
            let built = Arc::new(nodes_vec.into_iter().collect::<NodeMap>());
            let built_bytes = estimate_node_map_bytes(&built);
            if built_bytes <= MAX_SINGLE_STORAGE_ENTRY_BYTES {
                ResolvedStorageTrie::Full(built)
            } else {
                drop(built);
                let mut re_upper = Vec::new();
                let mut l1: [HistoricalSubtree; 16] =
                    std::array::from_fn(|_| HistoricalSubtree::Empty);
                for (n0, subtree) in l1.iter_mut().enumerate() {
                    let base = n0 * 16;
                    let children: [HistoricalSubtree; 16] =
                        std::array::from_fn(|n1| level2_summaries[base + n1].clone());
                    *subtree = combine_16_subtrees(
                        &[n0 as u8],
                        &children,
                        &mut lookup_singleton,
                        &mut re_upper,
                    )?;
                }
                let root_s = combine_16_subtrees(&[], &l1, &mut lookup_singleton, &mut re_upper)?;
                let _ = finalize_root_summary(&root_s, &mut lookup_singleton, &mut re_upper)?;
                ResolvedStorageTrie::Chunked(Arc::new(ChunkedStorageTrie {
                    upper_nodes: re_upper.into_iter().collect(),
                    level2_summaries,
                }))
            }
        } else {
            ResolvedStorageTrie::Chunked(Arc::new(ChunkedStorageTrie {
                upper_nodes: upper_vec.into_iter().collect(),
                level2_summaries,
            }))
        };

        let resolved_bytes = estimate_resolved_storage_bytes(&resolved);
        if resolved_bytes <= MAX_SINGLE_STORAGE_ENTRY_BYTES
            && self.shared_cache.current_epoch() == self.cache_epoch
        {
            self.shared_cache
                .storage_tries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(shared_key, resolved.clone(), resolved_bytes);
        }
        Ok(Some(resolved))
    }

    fn build_verified_storage_bucket(
        &self,
        hashed_address: H256,
        chunked: &ChunkedStorageTrie,
        b2: u8,
    ) -> Result<Arc<NodeMap>, StoreError> {
        let _permit = self.shared_cache.proof_build_gate.acquire();
        let p2 = [b2 >> 4, b2 & 0x0f];
        let entries = enumerate_historical_storage_prefix(&self.reader, hashed_address, &p2)?;
        check_proof_workspace_entries(
            &entries,
            &format!("storage {hashed_address:#x} bucket {b2:#04x}"),
        )?;
        let mut nodes_vec = Vec::new();
        let summary = build_bucket_mpt(&p2, &entries, &mut nodes_vec);
        let expected = &chunked.level2_summaries[usize::from(b2)];
        if &summary != expected {
            return Err(StoreError::Custom(format!(
                "native sparse storage bucket {b2:#04x} commitment mismatch for {hashed_address:#x} \
                 at block {}",
                self.reader.target_block
            )));
        }
        Ok(Arc::new(nodes_vec.into_iter().collect()))
    }

    /// Look up one RLP-encoded storage trie node at `path`, authenticating the reconstructed
    /// storage trie root against `self.expected_state_root` (fail closed).
    pub fn get_storage_node(
        self: &Arc<Self>,
        hashed_address: H256,
        path: &Nibbles,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(resolved) = self.resolve_storage_trie(hashed_address)? else {
            return Ok(None);
        };
        match resolved {
            ResolvedStorageTrie::Full(map) => Ok(map.get(path).cloned()),
            ResolvedStorageTrie::Chunked(chunked) => {
                if let Some(node) = chunked.upper_nodes.get(path) {
                    return Ok(Some(node.clone()));
                }
                if path.len() < 2 {
                    return Ok(None);
                }
                let b2 = ((path.at(0) << 4) | path.at(1)) as u8;
                let bucket_map =
                    self.build_verified_storage_bucket(hashed_address, &chunked, b2)?;
                Ok(bucket_map.get(path).cloned())
            }
        }
    }
}

/// Read-only [`TrieDB`] over a block's account trie backed by [`NativeSparseTries`].
pub struct NativeAccountTrieDB {
    tries: Arc<NativeSparseTries>,
}

impl NativeAccountTrieDB {
    pub fn new(tries: Arc<NativeSparseTries>) -> Self {
        Self { tries }
    }
}

impl TrieDB for NativeAccountTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        self.tries
            .get_account_node(&key)
            .map_err(|e| TrieError::DbError(e.into()))
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        Err(TrieError::DbError(
            StoreError::Custom("cannot write to read-only native archive trie".to_string()).into(),
        ))
    }

    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        keys.iter().map(|k| self.get(k.clone())).collect()
    }
}

/// Read-only [`TrieDB`] over one account's storage trie backed by [`NativeSparseTries`].
///
/// Retains this single contract's verified [`ResolvedStorageTrie`] (and, for large chunked
/// contracts, a bounded LRU of verified depth-2 buckets) for the handle's lifetime so multi-node
/// proofs against large contracts build upper commitments and active buckets at most once while
/// keeping peak RAM strictly bounded.
pub struct NativeStorageTrieDB {
    tries: Arc<NativeSparseTries>,
    hashed_address: H256,
    cached_trie: Mutex<Option<Option<ResolvedStorageTrie>>>,
    bucket_cache: Mutex<BoundedCache<u8, Arc<NodeMap>>>,
}

impl NativeStorageTrieDB {
    pub fn new(tries: Arc<NativeSparseTries>, hashed_address: H256) -> Self {
        Self {
            tries,
            hashed_address,
            cached_trie: Mutex::new(None),
            bucket_cache: Mutex::new(BoundedCache::new(
                MAX_LOCAL_STORAGE_BUCKETS,
                MAX_LOCAL_STORAGE_BUCKET_BYTES,
            )),
        }
    }

    fn resolved_trie(&self) -> Result<Option<ResolvedStorageTrie>, StoreError> {
        let mut slot = self
            .cached_trie
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = slot.as_ref() {
            return Ok(existing.clone());
        }
        let resolved = self.tries.resolve_storage_trie(self.hashed_address)?;
        *slot = Some(resolved.clone());
        Ok(resolved)
    }

    fn get_chunked_bucket(
        &self,
        chunked: &ChunkedStorageTrie,
        b2: u8,
    ) -> Result<Arc<NodeMap>, StoreError> {
        {
            let cache = self
                .bucket_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(hit) = cache.get(&b2) {
                return Ok(hit);
            }
        }
        let built = self
            .tries
            .build_verified_storage_bucket(self.hashed_address, chunked, b2)?;
        let bytes = estimate_node_map_bytes(&built);
        self.bucket_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(b2, Arc::clone(&built), bytes);
        Ok(built)
    }
}

impl TrieDB for NativeStorageTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let Some(resolved) = self
            .resolved_trie()
            .map_err(|e| TrieError::DbError(e.into()))?
        else {
            return Ok(None);
        };
        match resolved {
            ResolvedStorageTrie::Full(map) => Ok(map.get(&key).cloned()),
            ResolvedStorageTrie::Chunked(chunked) => {
                if let Some(node) = chunked.upper_nodes.get(&key) {
                    return Ok(Some(node.clone()));
                }
                if key.len() < 2 {
                    return Ok(None);
                }
                let b2 = ((key.at(0) << 4) | key.at(1)) as u8;
                let bucket_map = self
                    .get_chunked_bucket(&chunked, b2)
                    .map_err(|e| TrieError::DbError(e.into()))?;
                Ok(bucket_map.get(&key).cloned())
            }
        }
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        Err(TrieError::DbError(
            StoreError::Custom("cannot write to read-only native archive storage trie".to_string())
                .into(),
        ))
    }

    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        keys.iter().map(|k| self.get(k.clone())).collect()
    }
}

// ============================================================================
// Binary codec helpers
// ============================================================================

fn read_u8(input: &mut &[u8], label: &str) -> Result<u8, StoreError> {
    let (&first, rest) = input
        .split_first()
        .ok_or_else(|| StoreError::Custom(format!("truncated {label}")))?;
    *input = rest;
    Ok(first)
}

fn read_bytes<'a>(input: &mut &'a [u8], len: usize, label: &str) -> Result<&'a [u8], StoreError> {
    if input.len() < len {
        return Err(StoreError::Custom(format!(
            "truncated {label}: need {len} bytes, have {}",
            input.len()
        )));
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

fn read_h256(input: &mut &[u8], label: &str) -> Result<H256, StoreError> {
    Ok(H256::from_slice(read_bytes(input, 32, label)?))
}

fn encode_packed_nibbles(nibbles: &[u8], out: &mut Vec<u8>) {
    debug_assert!(nibbles.len() <= 64);
    out.push(nibbles.len() as u8);
    let mut i = 0;
    while i < nibbles.len() {
        let hi = nibbles[i] & 0x0f;
        let lo = if i + 1 < nibbles.len() {
            nibbles[i + 1] & 0x0f
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
}

fn decode_packed_nibbles(input: &mut &[u8]) -> Result<Vec<u8>, StoreError> {
    let len = usize::from(read_u8(input, "packed nibble length")?);
    if len > 64 {
        return Err(StoreError::Custom(format!(
            "packed nibble length {len} exceeds 64"
        )));
    }
    let byte_len = len.div_ceil(2);
    let raw = read_bytes(input, byte_len, "packed nibbles")?;
    let mut out = Vec::with_capacity(len);
    for (idx, &b) in raw.iter().enumerate() {
        out.push(b >> 4);
        if idx * 2 + 1 < len {
            out.push(b & 0x0f);
        }
    }
    Ok(out)
}

// ============================================================================
// Differential & Codec Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_trie::{InMemoryTrieDB, Trie};
    use std::collections::{BTreeMap, HashMap};

    struct MapTrieDB(HashMap<Nibbles, Vec<u8>>);

    impl TrieDB for MapTrieDB {
        fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
            Ok(self.0.get(&key).cloned())
        }

        fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
            Ok(())
        }
    }

    fn verify_against_reference_trie(entries: &[(H256, Vec<u8>)], probe_keys: &[H256]) {
        // 1. Reference `ethrex_trie::Trie`.
        let mut ref_trie = Trie::new(Box::new(InMemoryTrieDB::new_empty()));
        for (k, v) in entries {
            ref_trie
                .insert(k.as_bytes().to_vec(), v.clone())
                .expect("insert");
        }
        let ref_root = ref_trie.hash(&NativeCrypto).expect("ref hash");

        // 2. Direct `build_bucket_mpt(&[], ...)` + `finalize_root_summary`.
        let mut sorted = entries.to_vec();
        sorted.sort_unstable_by_key(|(k, _)| *k);
        let mut nodes_direct = Vec::new();
        let summary_direct = build_bucket_mpt(&[], &sorted, &mut nodes_direct);
        let lookup_map: BTreeMap<H256, Vec<u8>> = sorted.iter().cloned().collect();
        let root_direct = finalize_root_summary(
            &summary_direct,
            &mut |k| Ok(lookup_map[&k].clone()),
            &mut nodes_direct,
        )
        .expect("direct root");
        assert_eq!(
            root_direct, ref_root,
            "direct build_bucket_mpt root mismatch"
        );

        // 3. Depth-3 sharded `build_bucket_mpt` + `combine_all_level3_to_root`!
        let mut per_bucket: Vec<Vec<(H256, Vec<u8>)>> = vec![Vec::new(); NATIVE_LEVEL3_BUCKETS];
        for (k, v) in &sorted {
            per_bucket[bucket_index_3(k)].push((*k, v.clone()));
        }
        let mut nodes_sharded = Vec::new();
        let mut l3 = Vec::with_capacity(NATIVE_LEVEL3_BUCKETS);
        for (b3, bucket_entries) in per_bucket.iter().enumerate() {
            let p3 = prefix_3_nibbles(b3);
            l3.push(build_bucket_mpt(&p3, bucket_entries, &mut nodes_sharded));
        }
        let (root_sharded, compact_root) = combine_all_level3_to_root(
            &l3,
            &mut |k| Ok(lookup_map[&k].clone()),
            &mut nodes_sharded,
        )
        .expect("sharded root");
        assert_eq!(root_sharded, ref_root, "depth-3 sharded root mismatch");

        // Round-trip encode/decode `HistoricalRootSummary` and all 16 shards!
        let encoded_root = compact_root.encode();
        assert_eq!(
            HistoricalRootSummary::decode(&encoded_root).expect("decode root"),
            compact_root
        );
        for shard in 0..16usize {
            let slice = &l3[shard * 256..(shard + 1) * 256];
            let enc = encode_state_shard(slice).expect("encode shard");
            let dec = decode_state_shard(&enc).expect("decode shard");
            assert_eq!(dec, slice);
        }

        // 4. Open `Trie::open(MapTrieDB(nodes_sharded), ref_root)` and verify EVERY inclusion
        //    and exclusion proof matches `ref_trie.get_proof` bit-for-bit!
        let db_map: HashMap<Nibbles, Vec<u8>> = nodes_sharded.into_iter().collect();
        let reconstructed = Trie::open(Box::new(MapTrieDB(db_map)), ref_root);
        for k in probe_keys {
            let want_val = ref_trie.get(k.as_bytes()).expect("ref get");
            let got_val = reconstructed.get(k.as_bytes()).expect("reconstructed get");
            assert_eq!(got_val, want_val, "value mismatch for key {k:#x}");

            let want_proof = ref_trie.get_proof(k.as_bytes()).expect("ref proof");
            let got_proof = reconstructed
                .get_proof(k.as_bytes())
                .expect("reconstructed proof");
            assert_eq!(got_proof, want_proof, "proof mismatch for key {k:#x}");
        }
    }

    #[test]
    fn differential_mpt_matches_reference_trie_across_structural_edge_cases() {
        // Case 0: empty trie.
        verify_against_reference_trie(&[], &[H256::repeat_byte(0x11)]);

        // Case 1: single leaf (inline < 32 B AND hashed >= 32 B).
        let k1 = keccak(b"solo-account");
        verify_against_reference_trie(&[(k1, vec![0x01])], &[k1, keccak(b"absent")]);
        verify_against_reference_trie(&[(k1, vec![0xaa; 64])], &[k1, keccak(b"absent")]);

        // Case 2: two adjacent keys sharing 63 nibbles with tiny 1-byte values (inline leaves +
        // inline branch inside extension!).
        let mut a_bytes = [0x12u8; 32];
        let mut b_bytes = [0x12u8; 32];
        a_bytes[31] = 0x10;
        b_bytes[31] = 0x11;
        let ka = H256(a_bytes);
        let kb = H256(b_bytes);
        let kc = H256([0x12u8; 32]);
        verify_against_reference_trie(
            &[(ka, vec![0x01]), (kb, vec![0x02])],
            &[ka, kb, kc, H256::repeat_byte(0xff)],
        );

        // Case 3: dense single D=3 bucket + sparse singletons across different shards (triggers
        // extensions above D=3, singleton propagation, and branch collapses).
        let mut entries = Vec::new();
        for i in 0..40u64 {
            let mut h = keccak(i.to_be_bytes()).0;
            h[0] = 0xab;
            h[1] = (0xc0) | (h[1] & 0x0f);
            entries.push((H256(h), vec![0x80 + (i as u8 % 50); (i as usize % 45) + 1]));
        }
        // Add 3 singletons in other shards.
        for tag in [0x01u8, 0x77, 0xf3] {
            let mut h = keccak([tag]).0;
            h[0] = tag;
            entries.push((H256(h), vec![tag; 40]));
        }
        let mut probes: Vec<H256> = entries.iter().map(|(k, _)| *k).collect();
        probes.push(H256::repeat_byte(0xab));
        probes.push(H256::repeat_byte(0x00));
        probes.push(H256::repeat_byte(0xff));
        verify_against_reference_trie(&entries, &probes);

        // Case 4: 500 pseudo-random accounts across all 16 shards.
        let mut many = Vec::new();
        for i in 0..500u64 {
            let k = keccak(format!("acct-{i}").as_bytes());
            let v = AccountState {
                nonce: i,
                balance: ethrex_common::U256::from(i * 1000 + 7),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }
            .encode_to_vec();
            many.push((k, v));
        }
        let probes_many: Vec<H256> = many
            .iter()
            .take(50)
            .map(|(k, _)| *k)
            .chain((0..20u64).map(|i| keccak(format!("missing-{i}").as_bytes())))
            .collect();
        verify_against_reference_trie(&many, &probes_many);
    }

    #[test]
    fn codecs_round_trip_manifests_dirty_sets_and_subtrees() {
        let m = MerkleCheckpointManifest {
            block_number: 4096,
            block_hash: H256::repeat_byte(0x42),
            state_root: H256::repeat_byte(0x99),
            anchor_depth: 3,
        };
        assert_eq!(MerkleCheckpointManifest::decode(&m.encode()).unwrap(), m);

        let sparse = DirtyBucketSet::from_buckets(vec![4095, 0, 12, 12, 4095]);
        assert!(matches!(sparse, DirtyBucketSet::Sparse(ref v) if v == &[0, 12, 4095]));
        assert_eq!(DirtyBucketSet::decode(&sparse.encode()).unwrap(), sparse);

        let dense = DirtyBucketSet::from_buckets((0..400u16).map(|i| i * 10).collect());
        assert!(matches!(dense, DirtyBucketSet::Dense(_)));
        assert_eq!(DirtyBucketSet::decode(&dense.encode()).unwrap(), dense);
        let mut mask = [0u64; 64];
        dense.merge_into(&mut mask);
        assert!(is_bucket_dirty(&mask, 0));
        assert!(is_bucket_dirty(&mask, 3990));
        assert!(!is_bucket_dirty(&mask, 1));
    }
}
