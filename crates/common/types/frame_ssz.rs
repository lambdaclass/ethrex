//! SHAKE256/320 SSZ Merkleization of EIP-8141 frame transactions and receipts.
//!
//! EIP-8141 §Merkleization derives the signature hash, the transaction hash, the
//! payload hash and the values the transaction and receipt tries hold for a frame
//! transaction from `hash_tree_root` over SSZ objects: the `shake256_320` hasher of
//! EIP-8526, the progressive containers of EIP-7495, the progressive lists of
//! EIP-7916 and the compatible unions of EIP-8016, signed as EIP-6493 specifies.
//! The objects are Merkleized, never serialized.
//!
//! With this hasher every chunk and every node is 40 bytes: a basic value is its
//! little-endian bytes right-padded with zeros, a byte vector its bytes
//! right-padded, and two nodes hash to the first 40 bytes of the SHAKE256 output of
//! their concatenation.
//!
//! Every routine here is total on its input or reports why it has no root: a proof
//! frame without a well-formed claim, a fee field of 2**128 or more, which the SSZ
//! `uint128` cannot hold, and a log with more topics than `MAX_TOPICS_PER_LOG`.
//! Nothing panics, and memory grows only with the input: an empty subtree is a
//! precomputed zero hash, never a run of zero chunks.

use std::{borrow::Cow, fmt::Display, sync::LazyLock};

use ethereum_types::{Address, H256, U256};

use super::{
    Frame, FrameReceipt, FrameTransaction, Log, ProofClaimError, ProofParts, committed_proof_length,
};

/// EIP-8526 `BYTES_PER_CHUNK` for the `shake256_320` hasher: the size of every
/// chunk and every node.
pub const SSZ_BYTES_PER_CHUNK: usize = 40;

/// A 40-byte SSZ chunk or node.
pub type SszRoot = [u8; SSZ_BYTES_PER_CHUNK];

/// EIP-8141 `DOMAIN_FRAME_TX`, the EIP-6493 domain a frame transaction's signature
/// hash is taken under.
pub const DOMAIN_FRAME_TX: [u8; 4] = [0x06, 0x00, 0x00, 0x08];

/// The EIP-6493 prefix of a `shake256_320` signing preimage.
pub const SHAKE256_320_SSZ_SIGNING_PREFIX: u8 = 0x81;

/// The length of a signing preimage: the prefix, the payload root and the domain,
/// each root 40 bytes.
pub const SIGNING_PREIMAGE_LENGTH: usize = 1 + 2 * SSZ_BYTES_PER_CHUNK;

/// EIP-8141 `MAX_TOPICS_PER_LOG`: the capacity of a `Log`'s `topics` list.
pub const MAX_TOPICS_PER_LOG: usize = 4;

/// The selector of the only variant of each EIP-8141 compatible union: `Frame`,
/// `FrameTransactionPayload`, `FrameReceipt` and `Receipt`.
const BASIC_VARIANT_SELECTOR: u8 = 0x01;

/// The zero chunk, which is also the root of an empty progressive list.
const ZERO_CHUNK: SszRoot = [0; SSZ_BYTES_PER_CHUNK];

/// The zero hashes the subtrees below use, `ZERO_HASHES[d]` being the root of
/// `2**d` zero chunks. A subtree deeper than the table, which no input that fits in
/// memory reaches, is hashed level by level instead.
const ZERO_HASH_DEPTHS: usize = 65;

static ZERO_HASHES: LazyLock<[SszRoot; ZERO_HASH_DEPTHS]> = LazyLock::new(|| {
    let mut table = [ZERO_CHUNK; ZERO_HASH_DEPTHS];
    let mut node = ZERO_CHUNK;
    for slot in table.iter_mut() {
        *slot = node;
        node = hash_nodes(&node, &node);
    }
    table
});

/// Why a frame transaction or a frame transaction's receipt has no SHAKE256/320
/// tree hash. No valid transaction or receipt lacks one: static validation rejects
/// the first two, the EVM emits at most four topics per log, and execution gives
/// every frame transaction's receipt its payer and per-frame receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHashError {
    /// A proof frame's data does not open with a well-formed claim, or its proof
    /// is `2**32` bytes or longer.
    Claim(ProofClaimError),
    /// `max_fee` is `2**128` or more, which the SSZ `uint128` cannot hold.
    MaxFeeTooLarge,
    /// `max_priority_fee_per_gas` is `2**128` or more.
    MaxPriorityFeeTooLarge,
    /// A log of a frame receipt has more topics than `MAX_TOPICS_PER_LOG`.
    TooManyTopics(usize),
    /// A frame transaction's receipt lacks its payer or its per-frame receipts.
    IncompleteReceipt,
}

impl From<ProofClaimError> for FrameHashError {
    fn from(error: ProofClaimError) -> Self {
        FrameHashError::Claim(error)
    }
}

impl Display for FrameHashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameHashError::Claim(error) => write!(f, "proof frame claim: {error}"),
            FrameHashError::MaxFeeTooLarge => write!(f, "max_fee is not below 2**128"),
            FrameHashError::MaxPriorityFeeTooLarge => {
                write!(f, "max_priority_fee_per_gas is not below 2**128")
            }
            FrameHashError::TooManyTopics(topics) => write!(
                f,
                "a log of {topics} topics exceeds MAX_TOPICS_PER_LOG ({MAX_TOPICS_PER_LOG})"
            ),
            FrameHashError::IncompleteReceipt => {
                write!(f, "a frame receipt without its payer or per-frame receipts")
            }
        }
    }
}

impl std::error::Error for FrameHashError {}

// ---------------------------------------------------------------------------
// Merkleization
// ---------------------------------------------------------------------------

/// EIP-8526 `hash_nodes`: the first 40 bytes of the SHAKE256 output of `a || b`.
pub fn hash_nodes(a: &SszRoot, b: &SszRoot) -> SszRoot {
    let mut pair = [0u8; 2 * SSZ_BYTES_PER_CHUNK];
    for (dst, src) in pair.iter_mut().zip(a.iter().chain(b.iter())) {
        *dst = *src;
    }
    ethrex_crypto::shake::shake256::<SSZ_BYTES_PER_CHUNK>(&pair)
}

/// The chunk of a value of `N` bytes: the bytes, right-padded with zeros. `N` is at
/// most a chunk, which the compiler checks.
fn chunk<const N: usize>(bytes: &[u8; N]) -> SszRoot {
    const { assert!(N <= SSZ_BYTES_PER_CHUNK) };
    let mut out = ZERO_CHUNK;
    for (dst, src) in out.iter_mut().zip(bytes.iter()) {
        *dst = *src;
    }
    out
}

/// The chunk of a list or byte list length, a `uint256`.
fn length_chunk(length: usize) -> SszRoot {
    chunk(&length.to_le_bytes())
}

/// The root of `2**depth` zero chunks.
fn zero_hash(depth: u32) -> SszRoot {
    if let Some(root) = usize::try_from(depth)
        .ok()
        .and_then(|depth| ZERO_HASHES.get(depth))
    {
        return *root;
    }
    (0..depth).fold(ZERO_CHUNK, |node, _| hash_nodes(&node, &node))
}

/// The number of bytes a subtree of `2**depth` chunks holds, or `usize::MAX` when
/// that does not fit a `usize`: no slice is longer.
fn subtree_capacity(depth: u32) -> usize {
    1usize
        .checked_shl(depth)
        .and_then(|chunks| chunks.checked_mul(SSZ_BYTES_PER_CHUNK))
        .unwrap_or(usize::MAX)
}

/// The root of the tree of `2**depth` chunks whose leaves are `bytes` cut into
/// chunks, the last one right-padded with zeros, then zero chunks. The callers pass
/// at most `subtree_capacity(depth)` bytes, and each half gets at most the capacity
/// of its own depth, so a leaf never holds more than one chunk.
fn merkleize_packed(bytes: &[u8], depth: u32) -> SszRoot {
    if bytes.is_empty() {
        return zero_hash(depth);
    }
    let Some(child_depth) = depth.checked_sub(1) else {
        let mut leaf = ZERO_CHUNK;
        for (dst, src) in leaf.iter_mut().zip(bytes.iter()) {
            *dst = *src;
        }
        return leaf;
    };
    let (left, right) = bytes.split_at(subtree_capacity(child_depth).min(bytes.len()));
    hash_nodes(
        &merkleize_packed(left, child_depth),
        &merkleize_packed(right, child_depth),
    )
}

/// EIP-7916 `merkleize_progressive` over packed chunks: successive subtrees of 1,
/// 4, 16, ... chunks, the root of each hashed with the root of the rest, and an
/// empty rest the zero chunk. Each level quadruples its subtree, so the recursion is
/// at most 33 levels deep for any slice.
fn merkleize_progressive_packed(bytes: &[u8], depth: u32) -> SszRoot {
    if bytes.is_empty() {
        return ZERO_CHUNK;
    }
    let (head, rest) = bytes.split_at(subtree_capacity(depth).min(bytes.len()));
    hash_nodes(
        &merkleize_packed(head, depth),
        &merkleize_progressive_packed(rest, depth.saturating_add(2)),
    )
}

/// SSZ `merkleize(chunks, limit)`: the root of the balanced tree of `limit`
/// leaves, rounded up to a power of two, holding `chunks` and then zero chunks.
/// `None` when `chunks` does not fit the limit.
pub fn merkleize(chunks: &[SszRoot], limit: usize) -> Option<SszRoot> {
    if chunks.len() > limit {
        return None;
    }
    let depth = limit.checked_next_power_of_two()?.trailing_zeros();
    Some(merkleize_packed(chunks.as_flattened(), depth))
}

/// EIP-7916 `merkleize_progressive` of `chunks`.
pub fn merkleize_progressive(chunks: &[SszRoot]) -> SszRoot {
    merkleize_progressive_packed(chunks.as_flattened(), 0)
}

/// The root of an EIP-7916 `ProgressiveList` of composite or 40-byte elements whose
/// roots are `roots`: their progressive Merkleization mixed in with their count.
pub fn progressive_list_root(roots: &[SszRoot]) -> SszRoot {
    hash_nodes(&merkleize_progressive(roots), &length_chunk(roots.len()))
}

/// The root of an EIP-7916 `ProgressiveByteList`: `data` packed into chunks, the
/// last right-padded with zeros, Merkleized progressively and mixed in with its
/// length in bytes.
pub fn progressive_byte_list_root(data: &[u8]) -> SszRoot {
    hash_nodes(
        &merkleize_progressive_packed(data, 0),
        &length_chunk(data.len()),
    )
}

/// The root of an EIP-7495 `ProgressiveContainer` whose `N` fields are all active:
/// the progressive Merkleization of the field roots mixed in with the
/// `active_fields` bitvector, `N` set bits packed little-endian into one chunk.
pub fn progressive_container_root<const N: usize>(field_roots: &[SszRoot; N]) -> SszRoot {
    const { assert!(N <= 8 * SSZ_BYTES_PER_CHUNK) };
    let mut active_fields = ZERO_CHUNK;
    for field in 0..N {
        if let Some(byte) = active_fields.get_mut(field / 8) {
            *byte |= 1 << (field % 8);
        }
    }
    hash_nodes(&merkleize_progressive(field_roots), &active_fields)
}

/// The root of a fixed `Container` of `N` fields: the field roots Merkleized into
/// a tree of `N` leaves rounded up to a power of two.
fn container_root<const N: usize>(field_roots: &[SszRoot; N]) -> SszRoot {
    let depth = N.next_power_of_two().trailing_zeros();
    merkleize_packed(field_roots.as_flattened(), depth)
}

/// The root of an EIP-8016 `CompatibleUnion` value: the root of the selected
/// variant's value mixed in with its selector, a `uint8`.
pub fn compatible_union_root(root: &SszRoot, selector: u8) -> SszRoot {
    hash_nodes(root, &chunk(&[selector]))
}

/// The root of a `uint128` held in a 256-bit field, or `None` at `2**128` or more:
/// the value is never truncated.
fn uint128_root(value: U256) -> Option<SszRoot> {
    u128::try_from(value)
        .ok()
        .map(|value| chunk(&value.to_le_bytes()))
}

fn uint256_root(value: U256) -> SszRoot {
    chunk(&value.to_little_endian())
}

fn address_root(address: &Address) -> SszRoot {
    chunk(address.as_fixed_bytes())
}

fn bytes32_root(value: &H256) -> SszRoot {
    chunk(value.as_fixed_bytes())
}

/// The root of a `FrameGasAmounts`: `[execution, state]`, each a `uint64`.
fn gas_amounts_root(execution: u64, state: u64) -> SszRoot {
    progressive_container_root(&[chunk(&execution.to_le_bytes()), chunk(&state.to_le_bytes())])
}

// ---------------------------------------------------------------------------
// Frame transaction
// ---------------------------------------------------------------------------

/// A frame's data as EIP-8141 `ssz_transaction` splits it.
struct FramePayloadData<'a> {
    /// The `data` the frame's `BasicFrame` holds: a proof frame's encoded claim,
    /// both length bytes included and before message substitution, followed by
    /// `uint32be(len(proof))`; any other frame's `data` as it is.
    data: Cow<'a, [u8]>,
    /// A proof frame's proof, which the transaction's `proofs` list holds.
    proof: Option<&'a [u8]>,
}

/// Splits `frame`'s data into what its `BasicFrame` holds and, for a proof frame,
/// its proof.
fn frame_payload_data(frame: &Frame) -> Result<FramePayloadData<'_>, FrameHashError> {
    if !frame.is_proof() {
        return Ok(FramePayloadData {
            data: Cow::Borrowed(frame.data.as_ref()),
            proof: None,
        });
    }
    let parts = ProofParts::parse(&frame.data)?;
    let proof_length = committed_proof_length(parts.proof.len())?;
    Ok(FramePayloadData {
        data: Cow::Owned([parts.claim, &proof_length].concat()),
        proof: Some(parts.proof),
    })
}

/// The root of a frame's `Frame` union, its `BasicFrame` variant holding `mode`,
/// `flags`, `target`, `limits`, `value` and the payload `data` (see
/// [`frame_payload_data`]).
pub fn frame_root(frame: &Frame) -> Result<SszRoot, FrameHashError> {
    let data = frame_payload_data(frame)?.data;
    let basic_frame = progressive_container_root(&[
        chunk(&[frame.mode]),
        chunk(&[frame.flags]),
        address_root(&frame.target),
        gas_amounts_root(frame.gas_limit, frame.state_gas_limit),
        uint256_root(frame.value),
        progressive_byte_list_root(&data),
    ]);
    Ok(compatible_union_root(&basic_frame, BASIC_VARIANT_SELECTOR))
}

/// The root of a frame transaction's `FrameTransactionPayload` union: every field of
/// the transaction, each proof frame holding its claim and the length of its proof
/// but not the proof. The signature hash is taken over it.
pub fn frame_tx_payload_root(tx: &FrameTransaction) -> Result<SszRoot, FrameHashError> {
    let max_fee = uint128_root(tx.max_fee).ok_or(FrameHashError::MaxFeeTooLarge)?;
    let max_priority_fee_per_gas =
        uint128_root(tx.max_priority_fee_per_gas).ok_or(FrameHashError::MaxPriorityFeeTooLarge)?;
    let nonce_keys: Vec<SszRoot> = tx.nonce_keys.iter().copied().map(uint256_root).collect();
    let frames = tx
        .frames
        .iter()
        .map(frame_root)
        .collect::<Result<Vec<_>, _>>()?;
    let blob_versioned_hashes: Vec<SszRoot> =
        tx.blob_versioned_hashes.iter().map(bytes32_root).collect();
    let payload = progressive_container_root(&[
        uint256_root(tx.chain_id),
        progressive_list_root(&nonce_keys),
        chunk(&tx.nonce.to_le_bytes()),
        address_root(&tx.sender),
        progressive_list_root(&frames),
        progressive_container_root(&[max_fee, max_priority_fee_per_gas]),
        progressive_list_root(&blob_versioned_hashes),
    ]);
    Ok(compatible_union_root(&payload, BASIC_VARIANT_SELECTOR))
}

/// The root of each proof of a frame transaction, in frame order: a
/// `ProgressiveByteList` per proof frame.
pub fn frame_tx_proof_roots(tx: &FrameTransaction) -> Result<Vec<SszRoot>, FrameHashError> {
    tx.frames
        .iter()
        .filter(|frame| frame.is_proof())
        .map(|frame| {
            let proof = frame_payload_data(frame)?.proof;
            Ok(progressive_byte_list_root(proof.unwrap_or_default()))
        })
        .collect()
}

/// The root of a frame transaction's `proofs` list.
pub fn frame_tx_proofs_root(tx: &FrameTransaction) -> Result<SszRoot, FrameHashError> {
    Ok(progressive_list_root(&frame_tx_proof_roots(tx)?))
}

/// `hash_tree_root(ssz_transaction(tx))`: the root of the fixed `Transaction`
/// container of the payload and the proofs. It commits to every proof byte.
pub fn frame_tx_root(tx: &FrameTransaction) -> Result<SszRoot, FrameHashError> {
    Ok(container_root(&[
        frame_tx_payload_root(tx)?,
        frame_tx_proofs_root(tx)?,
    ]))
}

/// The EIP-6493 signing preimage of a payload root:
/// `SHAKE256_320_SSZ_SIGNING_PREFIX || payload_root || DOMAIN_FRAME_TX`, the domain
/// right-padded with zeros to a chunk.
pub fn signing_preimage(payload_root: &SszRoot) -> [u8; SIGNING_PREIMAGE_LENGTH] {
    let domain = chunk(&DOMAIN_FRAME_TX);
    let mut preimage = [0u8; SIGNING_PREIMAGE_LENGTH];
    let bytes = std::iter::once(&SHAKE256_320_SSZ_SIGNING_PREFIX)
        .chain(payload_root.iter())
        .chain(domain.iter());
    for (dst, src) in preimage.iter_mut().zip(bytes) {
        *dst = *src;
    }
    preimage
}

// ---------------------------------------------------------------------------
// Frame transaction receipt
// ---------------------------------------------------------------------------

/// The root of a `Log`, a fixed container of `address`, `topics`, a fixed
/// `List[Bytes32, MAX_TOPICS_PER_LOG]`, and `data`, a `ProgressiveByteList`. A log
/// with more topics has none, and is refused before anything is computed for it. The
/// topics' chunks are kept on the stack, so the root takes no heap allocation.
pub fn log_root(log: &Log) -> Result<SszRoot, FrameHashError> {
    let topic_count = log.topics.len();
    if topic_count > MAX_TOPICS_PER_LOG {
        return Err(FrameHashError::TooManyTopics(topic_count));
    }
    let mut topics = [ZERO_CHUNK; MAX_TOPICS_PER_LOG];
    for (chunk, topic) in topics.iter_mut().zip(&log.topics) {
        *chunk = bytes32_root(topic);
    }
    let topics_root = topics
        .get(..topic_count)
        .and_then(|topics| merkleize(topics, MAX_TOPICS_PER_LOG))
        .ok_or(FrameHashError::TooManyTopics(topic_count))?;
    Ok(container_root(&[
        address_root(&log.address),
        hash_nodes(&topics_root, &length_chunk(topic_count)),
        progressive_byte_list_root(&log.data),
    ]))
}

/// The root of a frame receipt's `FrameReceipt` union, its `BasicFrameReceipt`
/// variant holding `status`, `gas_used` and `logs`.
pub fn frame_receipt_root(frame_receipt: &FrameReceipt) -> Result<SszRoot, FrameHashError> {
    let logs = frame_receipt
        .logs
        .iter()
        .map(log_root)
        .collect::<Result<Vec<_>, _>>()?;
    let basic_frame_receipt = progressive_container_root(&[
        chunk(&[frame_receipt.status]),
        gas_amounts_root(frame_receipt.gas_used, frame_receipt.state_gas_used),
        progressive_list_root(&logs),
    ]);
    Ok(compatible_union_root(
        &basic_frame_receipt,
        BASIC_VARIANT_SELECTOR,
    ))
}

/// `hash_tree_root(ssz_receipt(cumulative_gas_used, payer, frame_receipts))`: the
/// root of a frame transaction receipt's `Receipt` union.
pub fn frame_tx_receipt_root(
    cumulative_gas_used: u64,
    payer: &Address,
    frame_receipts: &[FrameReceipt],
) -> Result<SszRoot, FrameHashError> {
    let frame_receipts = frame_receipts
        .iter()
        .map(frame_receipt_root)
        .collect::<Result<Vec<_>, _>>()?;
    let receipt = progressive_container_root(&[
        chunk(&cumulative_gas_used.to_le_bytes()),
        address_root(payer),
        progressive_list_root(&frame_receipts),
    ]);
    Ok(compatible_union_root(&receipt, BASIC_VARIANT_SELECTOR))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known answers from the reference implementation of EIP-8141
    /// (`assets/eip-8141/frame_tx_hashes.py`), over chunk `i` = `[i + 1; 40]` and data
    /// byte `i` = `(7 * i + 3) % 256`.
    fn hex40(hex: &str) -> SszRoot {
        let bytes = hex::decode(hex).unwrap();
        bytes.try_into().unwrap()
    }

    fn chunks(count: usize) -> Vec<SszRoot> {
        (0..count).map(|i| [(i + 1) as u8; 40]).collect()
    }

    fn data(length: usize) -> Vec<u8> {
        (0..length).map(|i| ((i * 7 + 3) % 256) as u8).collect()
    }

    #[test]
    fn progressive_merkleization_matches_the_reference_at_every_subtree_boundary() {
        // Subtrees of 1, 4, 16 and 64 chunks fill at 1, 5, 21 and 85 chunks.
        let cases = [
            (
                0,
                "00000000000000000000000000000000000000000000000000000000000000000000000000000000",
                "e23705e003f45d695b63c3e87ab8fdc8226b493e61c42df923cc0f03b553aaafeb3e73f6eebbc399",
            ),
            (
                1,
                "770d8820f1a7cfb7d9e712b3e1e4835d6ac49c5866af4393297a8540a6e7939d0b7346575f2b7a51",
                "55d3d9ee47ed8c7c59f3fa912484a858163fa91b4cbb9dc82b4bc4c55f05f1e4e6fe2fdcc6196865",
            ),
            (
                2,
                "3546dc28eca3b30294702829a3162342d06822c136ad8d38b69bae07dc266e5a48b17e87e372ac8e",
                "d8dc3ca6931b0df161f2815cf0980564f1d861ffc938a58ed11ea6f5173f62412b4305539417eff8",
            ),
            (
                4,
                "ac487df8b82d3390e9bb5d4df5336a68176b32630c2da07dfa8e3185e0a9cfb653d62a9f6f0bc6ce",
                "03e9f22f39ded399a2580097d7a1f60a4de3ac2f537b51c9ff430d1d0f63ae1aa95858b3befe1242",
            ),
            (
                5,
                "b0ef4cab2da58053fb4eedb71fad8f1b77db78f9035e91eacddd8f93736d06d0eaf43afc2c594c77",
                "6c326e52ae51005934a9d1a183a921fc7fb2a368785ece86998fc2de9bd3378f265847a7736c0d20",
            ),
            (
                21,
                "501f42a2a1e7737243044aef3dd5b620dc72874442796d3c2eced9757cf64ad9de6dc68a3499a9cb",
                "b8ff0ab71ef9e667710ad3917d9b275164d0bf076683dc97fc666f7bc106c81d857ae621e3cc07f5",
            ),
            (
                22,
                "cd170c87d1e3a6bd5f414f5240134deddf3bf5ba32c0704620fd1a614c9a180cbab35171b6dd3dc3",
                "d800593ffbcf6e661d9efe64b6891bf316766d5b8350e0afdf33b762f2974ec1677342a725012e08",
            ),
            (
                85,
                "49e6aea47e0500103b8033a21376912b1587e901085697de95639762de956f304479b964cb35acc8",
                "438a97ab41f4e9c9608041c7caeb0e6e5d07b3a046c309a64254528f17aa2a7957d1547fba60410e",
            ),
            (
                86,
                "757cecf11cdf6817e611e573d8f78c05b94d737d7f28480036d275dbbf9c129e394ade5bd7257545",
                "9b9956862b607b53755297ef063933686e256c42b54fba3fcf5a911528a666da09c994b9fa6b3f3a",
            ),
        ];
        for (count, progressive, list) in cases {
            let chunks = chunks(count);
            assert_eq!(
                merkleize_progressive(&chunks),
                hex40(progressive),
                "{count} chunks"
            );
            assert_eq!(
                progressive_list_root(&chunks),
                hex40(list),
                "list of {count}"
            );
        }
    }

    #[test]
    fn a_byte_list_packs_its_last_chunk_with_zeros_and_mixes_in_its_length() {
        let cases = [
            (
                0,
                "e23705e003f45d695b63c3e87ab8fdc8226b493e61c42df923cc0f03b553aaafeb3e73f6eebbc399",
            ),
            (
                1,
                "0f758057fa1fecdb3dc299d6d781579c60ce6e29949fe5f1bbe520ba2969bb7eea432cf840ed7028",
            ),
            (
                39,
                "77863160f24b2bd2a37dbd9f345a268c622829aed786d57b55973dff8ee9d93e452a0a1bd14fbeea",
            ),
            (
                40,
                "8a03c0251081f3ecf852a896503cf297cff66e009cfd48e06e9e1f2a53383a082a53d5232fb9d766",
            ),
            (
                41,
                "56889d7189c50a4e085f7f758cb753ce33c1a9252d1e1244126d3380409b8bd422a64531c2bb0eb7",
            ),
            (
                200,
                "f6660350bbfaf52c1b977e52ede070405c9b50cf52eb700125494274f050b4f436ddcbf3162b3b0f",
            ),
            (
                1000,
                "100db27759d83a78cccacc2d35169b95bd98fd1dd75d01ff5d8507489ebf4f7ab1a151fef8c5d7d0",
            ),
        ];
        for (length, root) in cases {
            assert_eq!(
                progressive_byte_list_root(&data(length)),
                hex40(root),
                "{length} bytes"
            );
        }
        // A trailing zero changes the length, so it changes the root, although it
        // leaves the packed chunks as they were.
        assert_ne!(
            progressive_byte_list_root(&[1, 2, 3]),
            progressive_byte_list_root(&[1, 2, 3, 0])
        );
    }

    #[test]
    fn a_bounded_merkleization_pads_to_its_limit_and_refuses_more() {
        let cases = [
            "4b60482917ba589454090488e0b7246f1b559a69449c96b77fb7fec6159b17b5c4a785d238c5d69a",
            "d6c6738faf05635dcba351a8dddca7efb532ca8a83d1b6b5c96b2ea21df0525d9aa72188c51d1cd0",
            "680e29632f2e400929171e5ffd9e7242e5eb08fe883160fabb0bab735b34ccb13c7d647d6920021c",
            "f90fa33e0e558042739b7db40cbbbc6e8d115fc21def7e659a95a059b0217b1e2db2414247d8d818",
            "aba64859aa3a0208c40d96b6da1025f4d52e6baf8f5342aa9543ccc57512766a5badf601a359db7e",
        ];
        for (count, root) in cases.iter().enumerate() {
            assert_eq!(
                merkleize(&chunks(count), 4),
                Some(hex40(root)),
                "{count} of 4"
            );
        }
        assert_eq!(merkleize(&chunks(5), 4), None);
        assert_eq!(merkleize(&chunks(1), 0), None);
        assert_eq!(merkleize(&[], 0), Some(ZERO_CHUNK));
        // A limit that is no power of two pads to the next one.
        assert_eq!(merkleize(&chunks(3), 3), merkleize(&chunks(3), 4));
        // An empty tree of `2**d` leaves is the zero hash of depth `d`.
        assert_eq!(
            merkleize(&[], 16),
            Some(hex40(
                "673c24f691dea189fb9e8d685d9080c27ae14bd6332cba96d941805a102218a89ea3af20584d587f"
            ))
        );
    }

    #[test]
    fn a_progressive_container_mixes_in_one_active_bit_per_field() {
        assert_eq!(
            progressive_container_root(&[[1u8; 40]]),
            hex40(
                "55d3d9ee47ed8c7c59f3fa912484a858163fa91b4cbb9dc82b4bc4c55f05f1e4e6fe2fdcc6196865"
            )
        );
        assert_eq!(
            progressive_container_root(&[[1u8; 40], [2; 40]]),
            hex40(
                "e15009278fadcad83ba9287a0d399ddc29f80332c4bdfa4ffa7bb578b22ae1f5be72788cbf448030"
            )
        );
        assert_eq!(
            progressive_container_root(&[[1u8; 40], [2; 40], [3; 40]]),
            hex40(
                "b536b38cb8257a475351f08866301470ab02bcd40f6f1d3e3aee6f92729f8dfe8ad075082e524f66"
            )
        );
        assert_eq!(
            progressive_container_root(&[[1u8; 40], [2; 40], [3; 40], [4; 40], [5; 40], [6; 40]]),
            hex40(
                "abf9e223e6868460ddb275f79c17dcd754e091888e0039ff952ddc4f7e4ba33e322e142eea97dbee"
            )
        );
        assert_eq!(
            progressive_container_root(&[
                [1u8; 40], [2; 40], [3; 40], [4; 40], [5; 40], [6; 40], [7; 40]
            ]),
            hex40(
                "951be41030a28558cc67ea74f4e1115b124b6167b16439627db6fed712065e66b0ad9087ddcba293"
            )
        );
        assert_eq!(
            compatible_union_root(&[9u8; 40], 1),
            hex40(
                "360188bd03c0bd14990108893661c602600f20a382607d1e76e7fca10805c29676e8b377c6a231f8"
            )
        );
    }

    #[test]
    fn zero_hashes_beyond_the_table_are_computed_level_by_level() {
        let mut node = ZERO_CHUNK;
        for depth in 0..ZERO_HASH_DEPTHS as u32 + 3 {
            assert_eq!(zero_hash(depth), node, "depth {depth}");
            node = hash_nodes(&node, &node);
        }
        // A chunk under a tree deeper than any slice reaches still hashes up its
        // path, every sibling a zero hash.
        let mut expected = [7u8; 40];
        for depth in 0..70 {
            expected = hash_nodes(&expected, &zero_hash(depth));
        }
        assert_eq!(merkleize_packed(&[7u8; 40], 70), expected);
    }

    #[test]
    fn a_log_holds_at_most_four_topics() {
        let log = |topics: usize| Log {
            address: Address::repeat_byte(0x22),
            topics: (0..topics)
                .map(|i| H256::from_low_u64_be(i as u64))
                .collect(),
            data: bytes::Bytes::from_static(&[0x00, 0x80, 0xff]),
        };
        for topics in 0..=MAX_TOPICS_PER_LOG {
            assert!(log_root(&log(topics)).is_ok(), "{topics} topics");
        }
        assert_eq!(log_root(&log(5)), Err(FrameHashError::TooManyTopics(5)));
        let frame_receipt = FrameReceipt {
            status: 1,
            gas_used: 21_000,
            state_gas_used: 0,
            logs: vec![log(1), log(5)],
        };
        assert_eq!(
            frame_receipt_root(&frame_receipt),
            Err(FrameHashError::TooManyTopics(5))
        );
        assert_eq!(
            frame_tx_receipt_root(1, &Address::zero(), &[frame_receipt]),
            Err(FrameHashError::TooManyTopics(5))
        );
    }

    #[test]
    fn the_signing_preimage_is_the_prefix_the_payload_root_and_the_padded_domain() {
        let preimage = signing_preimage(&[0xab; 40]);
        assert_eq!(preimage.len(), 81);
        assert_eq!(preimage[0], 0x81);
        assert_eq!(&preimage[1..41], &[0xab; 40]);
        assert_eq!(&preimage[41..45], &[0x06, 0x00, 0x00, 0x08]);
        assert_eq!(&preimage[45..], &[0u8; 36]);
    }
}
