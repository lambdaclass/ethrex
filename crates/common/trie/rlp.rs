#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, format, string::ToString, vec::Vec};
use core::array;

// Contains RLP encoding and decoding implementations for Trie Nodes
// This encoding is only used to store the nodes in the DB, it is not the encoding used for hash computation
use ethereum_types::H256;
use ethrex_rlp::{
    constants::RLP_NULL,
    decode::{RLPDecode, decode_bytes, decode_rlp_item, get_item_with_prefix},
    encode::{RLPEncode, encode_length},
    error::RLPDecodeError,
    structs::Encoder,
};

use ethrex_crypto::NativeCrypto;

use super::node::{BranchNode, ExtensionNode, LeafNode, Node};
use crate::{Nibbles, NodeHash, NodeRef};

// SAFETY: `NativeCrypto` is used here instead of a crypto provider parameter because
// `RLPEncode` is a fixed trait signature that cannot accept extra parameters.
// This is safe in the `commit()` path: `NodeRef::commit()` recursively populates
// child `OnceLock` hashes before calling `encode()`, so `compute_hash_ref` returns
// cached values without invoking keccak. If `encode()` were called on uncommitted
// nodes (e.g. from `put_batch_no_alloc`), `NativeCrypto` would be used and the
// result stored in the `OnceLock` — but this only happens in native storage paths
// where `NativeCrypto` is the correct provider.
impl RLPEncode for BranchNode {
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        // Resolve each child's hash once: the length pass and the encode pass
        // both needed it, so a 16-choice branch was paying 32 resolutions.
        let hashes: [&NodeHash; 16] =
            array::from_fn(|i| self.choices[i].compute_hash_ref(&NativeCrypto));

        let value_len = <[u8] as RLPEncode>::length(&self.value);
        let payload_len = hashes
            .iter()
            .fold(value_len, |acc, hash| acc + RLPEncode::length(*hash));

        encode_length(payload_len, buf);
        for hash in hashes {
            match hash {
                NodeHash::Hashed(hash) => hash.0.encode(buf),
                NodeHash::Inline((_, 0)) => buf.put_u8(RLP_NULL),
                NodeHash::Inline((encoded, len)) => buf.put_slice(&encoded[..*len as usize]),
            }
        }
        <[u8] as RLPEncode>::encode(&self.value, buf);
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn rlp_bytes_encoded_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 1 && bytes[0] < 0x80 {
        1
    } else if len < 56 {
        1 + len
    } else {
        let len_bytes = (usize::BITS as usize / 8) - (len.leading_zeros() as usize / 8);
        1 + len_bytes + len
    }
}

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn push_rlp_list_header(payload_len: usize, buf: &mut Vec<u8>) {
    if payload_len < 56 {
        buf.push(0xc0 + payload_len as u8);
    } else {
        let be = payload_len.to_be_bytes();
        let start = (payload_len.leading_zeros() / 8) as usize;
        let len_bytes = be.len() - start;
        buf.push(0xf7 + len_bytes as u8);
        buf.extend_from_slice(&be[start..]);
    }
}

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn push_rlp_bytes(bytes: &[u8], buf: &mut Vec<u8>) {
    let len = bytes.len();
    if len == 1 && bytes[0] < 0x80 {
        buf.push(bytes[0]);
    } else if len < 56 {
        buf.push(0x80 + len as u8);
        buf.extend_from_slice(bytes);
    } else {
        let be = len.to_be_bytes();
        let start = (len.leading_zeros() / 8) as usize;
        let len_bytes = be.len() - start;
        buf.push(0xb7 + len_bytes as u8);
        buf.extend_from_slice(&be[start..]);
        buf.extend_from_slice(bytes);
    }
}

#[inline]
#[allow(clippy::as_conversions, clippy::indexing_slicing)]
fn push_node_hash(hash: &NodeHash, buf: &mut Vec<u8>) {
    match hash {
        NodeHash::Hashed(h) => {
            buf.push(0xa0);
            buf.extend_from_slice(&h.0);
        }
        NodeHash::Inline((_, 0)) => buf.push(RLP_NULL),
        NodeHash::Inline((encoded, len)) => buf.extend_from_slice(&encoded[..*len as usize]),
    }
}

impl BranchNode {
    /// Concrete-typed sibling of `<Self as RLPEncode>::encode`, appending into a
    /// `Vec<u8>` directly without `&mut dyn BufMut` vtable calls.
    #[inline]
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        let hashes: [&NodeHash; 16] =
            array::from_fn(|i| self.choices[i].compute_hash_ref(&NativeCrypto));

        let value_len = rlp_bytes_encoded_len(&self.value);
        let payload_len = hashes
            .iter()
            .fold(value_len, |acc, hash| acc + RLPEncode::length(*hash));

        buf.reserve(payload_len + 3);
        push_rlp_list_header(payload_len, buf);
        for hash in hashes {
            push_node_hash(hash, buf);
        }
        push_rlp_bytes(&self.value, buf);
    }
}

impl ExtensionNode {
    /// Zero-allocation monomorphic RLP encoding into `buf`.
    #[inline]
    #[allow(clippy::arithmetic_side_effects)]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        let child_hash = self.child.compute_hash_ref(&NativeCrypto);
        let child_len = RLPEncode::length(child_hash);
        let mut stack_compact = [0u8; 34];
        let heap_compact;
        let compact: &[u8] = if let Some(s) = self.prefix.encode_compact_into(&mut stack_compact) {
            s
        } else {
            heap_compact = self.prefix.encode_compact();
            &heap_compact
        };
        let payload_len = rlp_bytes_encoded_len(compact) + child_len;
        buf.reserve(payload_len + 3);
        push_rlp_list_header(payload_len, buf);
        push_rlp_bytes(compact, buf);
        push_node_hash(child_hash, buf);
    }
}

/// Zero-allocation monomorphic RLP encoding of a leaf `(partial, value)` directly into `buf`.
#[inline]
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn encode_leaf_into_vec(partial: &Nibbles, value: &[u8], buf: &mut Vec<u8>) {
    let mut stack_compact = [0u8; 34];
    let heap_compact;
    let compact: &[u8] = if let Some(s) = partial.encode_compact_into(&mut stack_compact) {
        s
    } else {
        heap_compact = partial.encode_compact();
        &heap_compact
    };
    let payload_len = rlp_bytes_encoded_len(compact) + rlp_bytes_encoded_len(value);
    buf.reserve(payload_len + 3);
    push_rlp_list_header(payload_len, buf);
    push_rlp_bytes(compact, buf);
    push_rlp_bytes(value, buf);
}

impl LeafNode {
    /// Zero-allocation monomorphic RLP encoding into `buf`.
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        encode_leaf_into_vec(&self.partial, &self.value, buf);
    }
}

impl Node {
    #[inline]
    pub fn encode_into_vec(&self, buf: &mut Vec<u8>) {
        match self {
            Node::Branch(n) => n.encode_into_vec(buf),
            Node::Extension(n) => n.encode_into_vec(buf),
            Node::Leaf(n) => n.encode_into_vec(buf),
        }
    }
}

impl RLPEncode for ExtensionNode {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let mut encoder = Encoder::new(buf).encode_bytes(&self.prefix.encode_compact());
        encoder = self.child.compute_hash(&NativeCrypto).encode(encoder);
        encoder.finish();
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPEncode for LeafNode {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_bytes(&self.partial.encode_compact())
            .encode_bytes(&self.value)
            .finish()
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPEncode for Node {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self {
            Node::Branch(n) => n.encode(buf),
            Node::Extension(n) => n.encode(buf),
            Node::Leaf(n) => n.encode(buf),
        }
    }

    fn encode_to_vec(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        self.encode_into_vec(&mut buf);
        buf
    }
}

impl RLPDecode for Node {
    #[allow(clippy::indexing_slicing)]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (is_list, payload, remaining) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::UnexpectedString);
        }
        if payload.is_empty() {
            return Err(RLPDecodeError::Custom(
                "Invalid arg count for Node, expected 2 or 17, got 0".to_string(),
            ));
        }

        let (item0, rest1) = take_rlp_item_fast(payload)?;
        if rest1.is_empty() {
            return Err(RLPDecodeError::Custom(
                "Invalid arg count for Node, expected 2 or 17, got 1".to_string(),
            ));
        }
        let (item1, mut rest) = take_rlp_item_fast(rest1)?;

        // 2-item list: Leaf or Extension node.
        if rest.is_empty() {
            let (path, _) = decode_bytes(item0)?;
            let path = Nibbles::try_decode_compact(path)?;
            let node = if path.is_leaf() {
                let (value, _) = decode_bytes(item1)?;
                LeafNode {
                    partial: path,
                    value: value.to_vec(),
                }
                .into()
            } else {
                // An extension exists to consume at least one nibble.
                if path.is_empty() {
                    return Err(RLPDecodeError::Custom(
                        "Extension node with an empty path".to_string(),
                    ));
                }
                // Unlike a branch slot, the child of an extension cannot be empty: the
                // extension is only there to lead to it.
                let child: NodeRef = decode_child_fast(item1)?.into();
                if !child.is_valid() {
                    return Err(RLPDecodeError::Custom(
                        "Extension node without a child".to_string(),
                    ));
                }
                ExtensionNode {
                    prefix: path,
                    child,
                }
                .into()
            };
            return Ok((node, remaining));
        }

        // Otherwise must be a 17-item Branch node: populate a heap-allocated `Box<BranchNode>`
        // directly in place (avoiding a 792-byte stack-to-heap copy), fast-pathing canonical
        // empty (`0x80`) and 32-byte hash (`0xA0 || [u8; 32]`) slots.
        let mut branch = Box::new(BranchNode {
            choices: BranchNode::EMPTY_CHOICES,
            value: Vec::new(),
        });
        branch.choices[0] = decode_child_fast(item0)?.into();
        branch.choices[1] = decode_child_fast(item1)?.into();

        for (i, choice) in branch.choices.iter_mut().enumerate().skip(2) {
            match rest.first().copied() {
                None => {
                    return Err(RLPDecodeError::Custom(format!(
                        "Invalid arg count for Node, expected 2 or 17, got {i}"
                    )));
                }
                Some(RLP_NULL) => {
                    rest = &rest[1..];
                }
                Some(0xA0) if rest.len() >= 33 => {
                    *choice = NodeRef::Hash(NodeHash::Hashed(H256::from_slice(&rest[1..33])));
                    rest = &rest[33..];
                }
                Some(_) => {
                    let (item, next) = get_item_with_prefix(rest)?;
                    *choice = decode_child(item)?.into();
                    rest = next;
                }
            }
        }

        if rest.is_empty() {
            return Err(RLPDecodeError::Custom(
                "Invalid arg count for Node, expected 2 or 17, got 16".to_string(),
            ));
        }

        if rest != [RLP_NULL] {
            let (item16, after16) = get_item_with_prefix(rest)?;
            if !after16.is_empty() {
                return Err(RLPDecodeError::Custom(
                    "Invalid arg count for Node, expected 2 or 17, got more than 17".to_string(),
                ));
            }
            let (value_bytes, _) = decode_bytes(item16)?;
            branch.value = value_bytes.to_vec();
        }

        Ok((Node::Branch(branch), remaining))
    }
}

#[inline(always)]
#[allow(clippy::indexing_slicing)]
fn take_rlp_item_fast(data: &[u8]) -> Result<(&[u8], &[u8]), RLPDecodeError> {
    match data.first().copied() {
        Some(RLP_NULL) => Ok((&data[..1], &data[1..])),
        Some(0xA0) if data.len() >= 33 => Ok((&data[..33], &data[33..])),
        _ => get_item_with_prefix(data),
    }
}

#[inline(always)]
#[allow(clippy::indexing_slicing)]
fn decode_child_fast(rlp: &[u8]) -> Result<NodeHash, RLPDecodeError> {
    if rlp == [RLP_NULL] {
        return Ok(NodeHash::default());
    }
    if rlp.len() == 33 && rlp[0] == 0xA0 {
        return Ok(NodeHash::Hashed(H256::from_slice(&rlp[1..33])));
    }
    decode_child(rlp)
}

/// Decodes a child reference: an empty string for no child, a 32-byte string
/// for the child's hash, or the child itself embedded as a list. A child is
/// embedded exactly when its encoding is a canonical RLP list shorter than a
/// hash, so noncanonical short strings (e.g. `0x81 0x01`), strings of length
/// other than 0 or 32, and embedded lists of 32 bytes or more are all rejected
/// (execution-specs #3934).
fn decode_child(rlp: &[u8]) -> Result<NodeHash, RLPDecodeError> {
    let (is_list, payload, rest) = decode_rlp_item(rlp)?;
    if !rest.is_empty() {
        return Err(RLPDecodeError::InvalidLength);
    }
    if is_list {
        if rlp.len() < 32 {
            Ok(NodeHash::from_slice(rlp))
        } else {
            Err(RLPDecodeError::InvalidLength)
        }
    } else {
        match payload.len() {
            0 => Ok(NodeHash::default()),
            32 => Ok(NodeHash::from_slice(payload)),
            _ => Err(RLPDecodeError::InvalidLength),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch whose first child is `child` spliced in as is, with the other
    /// fifteen slots and the value empty.
    fn branch_with_raw_child(child: &[u8]) -> Vec<u8> {
        let mut payload = child.to_vec();
        payload.extend_from_slice(&[RLP_NULL; 16]);
        let mut encoded = Vec::new();
        encode_length(payload.len(), &mut encoded);
        encoded.extend_from_slice(&payload);
        encoded
    }

    fn leaf(value_len: usize) -> Vec<u8> {
        LeafNode::new(Nibbles::from_hex(vec![1, 16]), vec![0xab; value_len]).encode_to_vec()
    }

    /// A two-item node with the raw hex-prefix path `path`, and a 32-byte string that reads
    /// as a leaf value or as the hash of an extension's child.
    fn path_node(path: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        Encoder::new(&mut buf)
            .encode_bytes(path)
            .encode_bytes(&[0xab; 32])
            .finish();
        buf
    }

    #[test]
    fn rejects_a_path_that_is_not_a_hex_prefix_encoding() {
        for path in [
            // No path at all.
            &[][..],
            // A first nibble above 3.
            &[0x40],
            &[0x41, 0x23],
            &[0xf0, 0x12],
            // An even path whose padding nibble is not 0.
            &[0x01],
            &[0x21, 0x23],
            &[0x2f, 0x23],
        ] {
            assert!(Node::decode(&path_node(path)).is_err(), "{path:02x?}");
        }
        for path in [
            &[0x1f][..],
            &[0x3f],
            &[0x00, 0x23],
            &[0x20, 0x23],
            // A leaf whose key ends at its parent.
            &[0x20],
        ] {
            let encoded = path_node(path);
            let node = Node::decode(&encoded).expect("canonical path");
            assert_eq!(node.encode_to_vec(), encoded, "{path:02x?}");
        }
    }

    #[test]
    fn rejects_an_extension_with_an_empty_path() {
        assert!(Node::decode(&path_node(&[0x00])).is_err());
    }

    /// An extension leads to a child. The empty string, which marks a free slot of a branch and
    /// the empty value of a leaf, is not one.
    #[test]
    fn rejects_an_extension_without_a_child() {
        let node = |path: &[u8], child: &[u8]| {
            let mut buf = Vec::new();
            Encoder::new(&mut buf)
                .encode_bytes(path)
                .encode_raw(child)
                .finish();
            Node::decode(&buf)
        };
        for path in [&[0x11][..], &[0x00, 0x23], &[0x15, 0x55, 0x55]] {
            assert!(node(path, &[RLP_NULL]).is_err(), "{path:02x?}");
            let embedded = leaf(20);
            for child in [&path_node(&[0x20])[2..], &embedded] {
                assert!(
                    matches!(node(path, child), Ok(Node::Extension(_))),
                    "{path:02x?} {child:02x?}"
                );
            }
        }
        // The same empty item in a leaf, and in every slot but one of a branch.
        assert!(matches!(node(&[0x20], &[RLP_NULL]), Ok(Node::Leaf(_))));
        assert!(Node::decode(&branch_with_raw_child(&leaf(20))).is_ok());
    }

    #[test]
    fn decodes_an_embedded_child_shorter_than_a_hash() {
        let child = leaf(20);
        assert!(child.len() < 32);
        let Node::Branch(branch) = Node::decode(&branch_with_raw_child(&child)).unwrap() else {
            panic!("expected a branch");
        };
        assert_eq!(branch.choices[0], NodeHash::from_slice(&child).into());
    }

    #[test]
    fn rejects_an_embedded_child_of_32_bytes_or_more() {
        // 32 bytes used to be read as a hash, and longer ones panicked.
        for value_len in [29, 30, 60] {
            let child = leaf(value_len);
            assert!(child.len() >= 32);
            assert!(Node::decode(&branch_with_raw_child(&child)).is_err());
        }
    }

    #[test]
    fn rejects_a_child_string_that_is_not_a_hash() {
        let mut child = vec![0x80 + 20];
        child.extend_from_slice(&[0xab; 20]);
        assert!(Node::decode(&branch_with_raw_child(&child)).is_err());
    }

    #[test]
    fn fast_branch_decoder_roundtrips_hashes_values_and_rejects_bad_arities() {
        // Full 16-hash branch with non-empty value + trailing bytes check
        let mut choices = BranchNode::EMPTY_CHOICES;
        for (i, choice) in choices.iter_mut().enumerate() {
            if i % 2 == 0 {
                *choice = NodeRef::Hash(NodeHash::Hashed(H256::repeat_byte(i as u8 + 1)));
            }
        }
        let branch: Node = BranchNode {
            choices,
            value: vec![0xde, 0xad, 0xbe, 0xef],
        }
        .into();
        let encoded = branch.encode_to_vec();
        let decoded = Node::decode(&encoded).unwrap();
        assert_eq!(decoded, branch);

        // Wrong arities: 0, 1, 3, 16, 18 empty items
        for count in [0usize, 1, 3, 16, 18] {
            let payload = vec![RLP_NULL; count];
            let mut buf = Vec::new();
            encode_length(payload.len(), &mut buf);
            buf.extend_from_slice(&payload);
            assert!(Node::decode(&buf).is_err(), "arity {count} must fail");
        }

        // Non-list input fails
        assert!(Node::decode(&[0x82, 0xaa, 0xbb]).is_err());

        // Truncated 0xA0 hash item inside branch fails
        let mut bad_payload = vec![0xA0, 0x11, 0x22];
        bad_payload.extend_from_slice(&[RLP_NULL; 16]);
        let mut bad_buf = Vec::new();
        encode_length(bad_payload.len(), &mut bad_buf);
        bad_buf.extend_from_slice(&bad_payload);
        assert!(Node::decode(&bad_buf).is_err());

        // Noncanonical short string (0x81 0x01) as a branch child must be rejected, not
        // accepted as an embedded inline node.
        assert!(Node::decode(&branch_with_raw_child(&[0x81, 0x01])).is_err());

        // Trailing suffix bytes: `decode_unfinished` returns the suffix, `decode` rejects it.
        let mut with_suffix = encoded;
        with_suffix.extend_from_slice(&[0xCA, 0xFE]);
        let (decoded_unfinished, rem) = Node::decode_unfinished(&with_suffix).unwrap();
        assert_eq!(decoded_unfinished, branch);
        assert_eq!(rem, &[0xCA, 0xFE]);
        assert!(Node::decode(&with_suffix).is_err());
    }
}
